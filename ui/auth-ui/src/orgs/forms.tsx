// The org forms: create, invite, change a role, and accept or decline an invitation.
// They use the slots, classNames and translator of `AuthUIProvider` (its
// default works without one) and the client of `OrgsProvider`. The server decides; the role lists
// only hide what it would refuse.
import { useCallback, useEffect, useId, useRef, useState, type FormEvent, type ReactNode } from "react";
import { joinClasses, useAuthUIContext, type AuthUIContextValue, type FormName, type PartElement } from "../react/context";
import type { PartProps } from "../react/slots";
import {
  assignableRoles,
  isValidSlug,
  suggestSlug,
  type InvitationRef,
  type OrgRole,
  type OrgsError,
  type OrgsErrorCode,
  type OrgsResult,
} from "../vitral/orgs";
import { useActiveOrganization, useInvitationPreview, useOrgActions, useOrgPermissions } from "./hooks";

export interface OrgFormProps {
  className?: string;
  onError?: (error: OrgsError) => void;
}

/** Shared with `members.tsx`; not exported from the entry. */
export interface OrgKit {
  ui: AuthUIContextValue;
  pending: boolean;
  error: OrgsError | null;
  notice: ReactNode;
  part(element: PartElement, extra?: string): PartProps;
  id(name: string): string;
  run<T>(call: () => Promise<OrgsResult<T>>, onOk: (value: T) => void): Promise<void>;
  reject(code: OrgsErrorCode): void;
  say(text: string | null): void;
  alert: ReactNode;
}

export function useOrgKit(form: FormName, props: OrgFormProps): OrgKit {
  const ui = useAuthUIContext();
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<OrgsError | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const busy = useRef(false);
  const mounted = useRef(true);
  const baseId = useId();
  const alertId = `${baseId}-alert`;
  const onError = props.onError;

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  useEffect(() => {
    if (!error || typeof document === "undefined") return;
    document.getElementById(alertId)?.focus();
  }, [error, alertId]);

  const part = useCallback(
    (element: PartElement, extra?: string): PartProps => {
      const name = `${form}.${element}` as const;
      return { "data-vitral-auth-part": name, className: joinClasses(ui.classNames[element], ui.classNames[name], extra) };
    },
    [form, ui.classNames],
  );

  const show = useCallback(
    (err: OrgsError) => {
      if (mounted.current) setError(err);
      onError?.(err);
    },
    [onError],
  );

  const run = useCallback(
    async <T,>(call: () => Promise<OrgsResult<T>>, onOk: (value: T) => void) => {
      if (busy.current) return;
      busy.current = true;
      setPending(true);
      setError(null);
      setNotice(null);
      let result: OrgsResult<T>;
      try {
        result = await call();
      } catch {
        result = { ok: false, error: { code: "unknown", message: "rejected" } };
      } finally {
        busy.current = false;
        if (mounted.current) setPending(false);
      }
      if (result.ok) onOk(result.value);
      else show(result.error);
    },
    [show],
  );

  const { Alert, Notice } = ui.components;
  return {
    ui,
    pending,
    error,
    notice: notice ? <Notice {...part("notice")}>{notice}</Notice> : null,
    part,
    id: (name) => `${baseId}-${name}`,
    run,
    reject: (code) => {
      setNotice(null);
      show({ code, message: "local check" });
    },
    say: (text) => {
      if (mounted.current) setNotice(text);
    },
    alert: error ? (
      <Alert id={alertId} {...part("alert")}>
        {ui.t(`orgs.errors.${error.code}`)}
      </Alert>
    ) : null,
  };
}

export function Title(p: { kit: OrgKit; id: string; children: ReactNode }) {
  return (
    <h2 id={p.id} tabIndex={-1} {...p.kit.part("title")}>
      {p.children}
    </h2>
  );
}

function Submit(p: { kit: OrgKit; children: ReactNode }) {
  const { Button } = p.kit.ui.components;
  return (
    <Button type="submit" variant="primary" disabled={p.kit.pending} {...p.kit.part("submit")}>
      {p.children}
    </Button>
  );
}

function RoleSelect(p: { kit: OrgKit; roles: readonly OrgRole[]; current: OrgRole; label: string }) {
  const { Field, Select } = p.kit.ui.components;
  const id = p.kit.id("role");
  const invalid = p.kit.error?.code === "invalid_role" || p.kit.error?.code === "owner_required";
  return (
    <Field htmlFor={id} label={p.label} invalid={invalid} {...p.kit.part("field")}>
      <Select
        id={id}
        name="role"
        options={p.roles.map((role) => ({ value: role, label: p.kit.ui.t(`orgs.roles.${role}`) }))}
        defaultValue={p.current}
        disabled={p.kit.pending}
        aria-invalid={invalid || undefined}
        {...p.kit.part("select")}
      />
    </Field>
  );
}

function readRole(form: HTMLFormElement, roles: readonly OrgRole[], fallback: OrgRole): OrgRole {
  const value = new FormData(form).get("role");
  return roles.find((role) => role === value) ?? fallback;
}

function readText(form: HTMLFormElement, name: string): string {
  const value = new FormData(form).get(name);
  return typeof value === "string" ? value : "";
}

// ---------------------------------------------------------------------------------------------

export interface CreateOrganizationFormProps extends OrgFormProps {
  /** After the org exists. It is also made the active org. */
  onCreated?: (org: { orgId: string; slug: string }) => void;
}

/** Name and slug. An empty slug is derived from the name (`Mi Equipo` → `mi-equipo`). */
export function CreateOrganizationForm(p: CreateOrganizationFormProps) {
  const kit = useOrgKit("orgs-create", p);
  const orgs = useOrgActions();
  const { setActive } = useActiveOrganization();
  const { t } = kit.ui;
  const { Form, Field, Input } = kit.ui.components;
  const titleId = kit.id("title");
  const invalid = kit.error?.code;
  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const formEl = event.currentTarget;
    const name = readText(formEl, "name").trim();
    const typed = readText(formEl, "slug").trim().toLowerCase();
    const slug = typed === "" ? suggestSlug(name) : typed;
    if (name === "") return kit.reject("invalid_name");
    if (!isValidSlug(slug)) return kit.reject("invalid_slug");
    void kit.run(
      () => orgs.create({ name, slug }),
      (value) => {
        setActive(value.orgId);
        kit.say(t("orgs.create.created"));
        formEl.reset();
        p.onCreated?.(value);
      },
    );
  };
  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending} aria-labelledby={titleId} {...kit.part("form", p.className)}>
      <Title kit={kit} id={titleId}>
        {t("orgs.create.title")}
      </Title>
      {kit.alert}
      <Field htmlFor={kit.id("name")} label={t("orgs.create.name")} invalid={invalid === "invalid_name"} {...kit.part("field")}>
        <Input
          id={kit.id("name")}
          name="name"
          type="text"
          autoComplete="organization"
          maxLength={100}
          required
          disabled={kit.pending}
          aria-invalid={invalid === "invalid_name" || undefined}
          {...kit.part("input")}
        />
      </Field>
      <Field
        htmlFor={kit.id("slug")}
        label={t("orgs.create.slug")}
        description={t("orgs.create.slugHint")}
        descriptionId={kit.id("slug-hint")}
        invalid={invalid === "invalid_slug" || invalid === "slug_taken"}
        {...kit.part("field")}
      >
        <Input
          id={kit.id("slug")}
          name="slug"
          type="text"
          autoComplete="off"
          autoCapitalize="none"
          spellCheck={false}
          maxLength={60}
          disabled={kit.pending}
          aria-invalid={invalid === "invalid_slug" || invalid === "slug_taken" || undefined}
          aria-describedby={kit.id("slug-hint")}
          {...kit.part("input")}
        />
      </Field>
      {kit.notice}
      <Submit kit={kit}>{kit.pending ? t("common.working") : t("orgs.create.submit")}</Submit>
    </Form>
  );
}

export interface InviteMemberFormProps extends OrgFormProps {
  orgId: string;
  /** What the caller may grant. Default: `assignable` from `orgs:myPermissions`. */
  roles?: readonly OrgRole[];
  onInvited?: (invitation: { invitationId: string; expiresAt: number }) => void;
}

/** Email and role. Hidden for someone who cannot invite. */
export function InviteMemberForm(p: InviteMemberFormProps) {
  const kit = useOrgKit("orgs-invite", p);
  const orgs = useOrgActions();
  const perms = useOrgPermissions(p.roles ? null : p.orgId);
  const roles = p.roles ?? perms.data?.assignable ?? [];
  const { t } = kit.ui;
  const { Form, Field, Input } = kit.ui.components;
  const titleId = kit.id("title");
  if (roles.length === 0) return null;
  const fallback: OrgRole = roles.includes("member") ? "member" : roles[roles.length - 1];
  const emailInvalid = kit.error?.code === "invalid_email" || kit.error?.code === "already_member" || kit.error?.code === "invitation_pending";
  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const formEl = event.currentTarget;
    const email = readText(formEl, "email").trim();
    if (!/^[^\s@]+@[^\s@]+$/.test(email)) return kit.reject("invalid_email");
    const role = readRole(formEl, roles, fallback);
    void kit.run(
      () => orgs.invite(p.orgId, email, role),
      (value) => {
        kit.say(t("orgs.invite.sent"));
        formEl.reset();
        p.onInvited?.(value);
      },
    );
  };
  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending} aria-labelledby={titleId} {...kit.part("form", p.className)}>
      <Title kit={kit} id={titleId}>
        {t("orgs.invite.title")}
      </Title>
      {kit.alert}
      <Field htmlFor={kit.id("email")} label={t("orgs.invite.email")} invalid={emailInvalid} {...kit.part("field")}>
        <Input
          id={kit.id("email")}
          name="email"
          type="email"
          inputMode="email"
          autoComplete="off"
          autoCapitalize="none"
          spellCheck={false}
          maxLength={254}
          required
          disabled={kit.pending}
          aria-invalid={emailInvalid || undefined}
          {...kit.part("input")}
        />
      </Field>
      <RoleSelect kit={kit} roles={roles} current={fallback} label={t("orgs.invite.role")} />
      {kit.notice}
      <Submit kit={kit}>{kit.pending ? t("common.working") : t("orgs.invite.submit")}</Submit>
    </Form>
  );
}

export interface MemberRoleFormProps extends OrgFormProps {
  orgId: string;
  userId: string;
  /** The member's current role. */
  role: OrgRole;
  /** What the caller may set on this member. Default: from `orgs:myPermissions` and `role`. */
  roles?: readonly OrgRole[];
  /** The select's label. Default "Role": in a list, say whose. */
  label?: string;
  onSaved?: (role: OrgRole) => void;
}

/** One member's role. Hidden when the caller cannot change it (an admin facing an owner). */
export function MemberRoleForm(p: MemberRoleFormProps) {
  const kit = useOrgKit("orgs-role", p);
  const orgs = useOrgActions();
  const perms = useOrgPermissions(p.roles ? null : p.orgId);
  const roles = p.roles ?? (perms.data ? assignableRoles(perms.data.role, p.role) : []);
  const { t } = kit.ui;
  const { Form } = kit.ui.components;
  if (roles.length === 0) return null;
  const current = roles.includes(p.role) ? p.role : roles[roles.length - 1];
  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const role = readRole(event.currentTarget, roles, current);
    void kit.run(
      () => orgs.setRole(p.orgId, p.userId, role),
      (value) => {
        kit.say(t("orgs.role.saved"));
        p.onSaved?.(value.role);
      },
    );
  };
  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending} {...kit.part("form", p.className)}>
      {kit.alert}
      {/* The input is uncontrolled: a role changed somewhere else needs a new one to show. */}
      <RoleSelect key={p.role} kit={kit} roles={roles} current={current} label={p.label ?? t("orgs.role.label")} />
      <Submit kit={kit}>{kit.pending ? t("common.working") : t("orgs.role.submit")}</Submit>
      {kit.notice}
    </Form>
  );
}

export interface InvitationAcceptProps extends OrgFormProps {
  /** From the email link (`invitationRefFromUrl(location.href)`); `null` when the link is broken. */
  invitation: InvitationRef | null;
  onAccepted?: (result: { orgId: string; role: OrgRole }) => void;
  onDeclined?: () => void;
  /** The clock used to show an expired invitation. Default `Date.now`. */
  now?: () => number;
}

function closedCode(status: string): OrgsErrorCode {
  if (status === "accepted") return "invitation_used";
  if (status === "expired") return "invitation_expired";
  return "invitation_invalid";
}

/** The invitation preview, then accept (needs the link's token) or decline. */
export function InvitationAccept(p: InvitationAcceptProps) {
  const kit = useOrgKit("orgs-invitation", p);
  const orgs = useOrgActions();
  const preview = useInvitationPreview(p.invitation);
  const [done, setDone] = useState<"accepted" | "declined" | null>(null);
  const { t } = kit.ui;
  const { Form, Button, Alert, Notice } = kit.ui.components;
  const titleId = kit.id("title");
  const now = p.now ?? Date.now;
  const data = preview.data;
  const org = data?.orgName ?? "";

  const standing = (code: OrgsErrorCode) => (
    <Alert id={kit.id("standing")} {...kit.part("alert")}>
      {t(`orgs.errors.${code}`)}
    </Alert>
  );
  let body: ReactNode;
  let actions = false;
  if (done === "accepted") body = <Notice {...kit.part("notice")}>{t("orgs.invitation.accepted", { org })}</Notice>;
  else if (done === "declined") body = <Notice {...kit.part("notice")}>{t("orgs.invitation.declined")}</Notice>;
  else if (!p.invitation) body = standing("invitation_invalid");
  else if (preview.error) body = standing(preview.error.code);
  else if (!data) body = <Notice {...kit.part("notice")}>{t("orgs.invitation.loading")}</Notice>;
  else if (data.status !== "pending") body = standing(closedCode(data.status));
  else if (now() >= data.expiresAt) body = standing("invitation_expired");
  else {
    actions = data.emailMatches;
    body = (
      <>
        <p {...kit.part("description")}>{t("orgs.invitation.body", { org })}</p>
        <p {...kit.part("description")}>{t("orgs.invitation.role", { role: t(`orgs.roles.${data.role}`) })}</p>
        {data.inviterName ? <p {...kit.part("description")}>{t("orgs.invitation.invitedBy", { name: data.inviterName })}</p> : null}
        {data.emailMatches ? null : <Notice {...kit.part("notice")}>{t("orgs.invitation.wrongAccount")}</Notice>}
      </>
    );
  }

  const ref = p.invitation;
  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!ref || !actions) return;
    void kit.run(
      () => orgs.acceptInvitation(ref),
      (value) => {
        setDone("accepted");
        p.onAccepted?.(value);
      },
    );
  };
  const decline = () => {
    if (!ref || !actions) return;
    void kit.run(
      () => orgs.declineInvitation(ref.orgId, ref.invitationId),
      () => {
        setDone("declined");
        p.onDeclined?.();
      },
    );
  };
  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending} aria-labelledby={titleId} {...kit.part("form", p.className)}>
      <Title kit={kit} id={titleId}>
        {t("orgs.invitation.title")}
      </Title>
      {kit.alert}
      {body}
      {actions ? (
        <>
          <Submit kit={kit}>{kit.pending ? t("common.working") : t("orgs.invitation.accept")}</Submit>
          <Button type="button" variant="secondary" disabled={kit.pending} onClick={decline} {...kit.part("button")}>
            {t("orgs.invitation.decline")}
          </Button>
        </>
      ) : null}
    </Form>
  );
}
