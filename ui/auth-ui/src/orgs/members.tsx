// The members of an org and its pending invitations, live, with what the caller may do on each row,
// and leaving the org. The server decides; the rows only hide what it would refuse.
import { useCallback, useEffect, useState, type ReactNode } from "react";
import { formatDate } from "../react/account-state";
import { InlineConfirm } from "../react/confirm";
import { assignableRoles, type OrgInvitation, type OrgMember, type OrgPermissions } from "../vitral/orgs";
import { InviteMemberForm, MemberRoleForm, Title, useOrgKit, type OrgFormProps, type OrgKit } from "./forms";
import { useInvitations, useMembers, useOrgActions, useOrgPermissions, type Live } from "./hooks";

function allows(permissions: OrgPermissions | undefined, permission: string): boolean {
  return permissions?.permissions.includes(permission) === true;
}

/** Known only with the whole list: with more rows to load, the server is the one that refuses. */
function isOnlyOwner(members: readonly OrgMember[], isDone: boolean): boolean {
  return isDone && members.filter((m) => m.role === "owner").length === 1;
}

function useFocusTitle(kit: OrgKit): { id: string; focus: () => void } {
  const id = kit.id("title");
  const focus = useCallback(() => {
    if (typeof document !== "undefined") document.getElementById(id)?.focus();
  }, [id]);
  return { id, focus };
}

function Section(p: { kit: OrgKit; titleId: string; title: string; busy?: boolean; className?: string; children: ReactNode }) {
  return (
    <section aria-busy={p.kit.pending || p.busy === true} aria-labelledby={p.titleId} {...p.kit.part("section", p.className)}>
      <Title kit={p.kit} id={p.titleId}>
        {p.title}
      </Title>
      {p.children}
    </section>
  );
}

function LiveState(p: { kit: OrgKit; live: Live<unknown> }) {
  const { Alert, Notice } = p.kit.ui.components;
  const { t } = p.kit.ui;
  if (p.live.error) {
    return (
      <Alert id={p.kit.id("standing")} {...p.kit.part("alert")}>
        {t(`orgs.errors.${p.live.error.code}`)}
      </Alert>
    );
  }
  return p.live.isLoading ? <Notice {...p.kit.part("notice")}>{t("common.loading")}</Notice> : null;
}

// ---------------------------------------------------------------------------------------------

export interface MembersListProps extends OrgFormProps {
  orgId: string;
  /**
   * The signed-in member as the scene knows them: `<issuer>|<userId>`. It marks their row and leaves out
   * "Remove" on it (that is `LeaveOrganization`). Without it, the server refuses that button.
   */
  currentUserId?: string;
  /** Rows per page. Default 50. */
  pageSize?: number;
}

export function MembersList(p: MembersListProps) {
  const kit = useOrgKit("orgs-members", p);
  const orgs = useOrgActions();
  const perms = useOrgPermissions(p.orgId).data;
  const members = useMembers(p.orgId, { pageSize: p.pageSize });
  const title = useFocusTitle(kit);
  // A longer page is another subscription: keep the rows on screen until it answers.
  const [kept, setKept] = useState<{ orgId: string; rows: OrgMember[] } | null>(null);
  useEffect(() => {
    if (members.data) setKept({ orgId: p.orgId, rows: members.data });
  }, [members.data, p.orgId]);
  const { t } = kit.ui;
  const { Button } = kit.ui.components;
  const rows = members.error ? undefined : (members.data ?? (kept?.orgId === p.orgId ? kept.rows : undefined));
  const onlyOwner = isOnlyOwner(rows ?? [], members.isDone);

  const remove = (member: OrgMember, name: string) =>
    void kit.run(
      () => orgs.removeMember(p.orgId, member.userId),
      () => {
        kit.say(t("orgs.members.removed", { name }));
        title.focus();
      },
    );

  return (
    <Section kit={kit} titleId={title.id} title={t("orgs.members.title")} busy={members.isLoading} className={p.className}>
      {rows ? null : <LiveState kit={kit} live={members} />}
      {kit.alert}
      {kit.notice}
      {rows ? (
        <ul aria-labelledby={title.id} {...kit.part("list")}>
          {rows.map((member) => {
            const name = member.name ?? member.email ?? member.userId;
            const self = member.userId === p.currentUserId;
            const stuck = member.role === "owner" && onlyOwner;
            const roles = allows(perms, "member:update") && !stuck ? assignableRoles(perms?.role, member.role) : [];
            const removable =
              allows(perms, "member:delete") && !self && !stuck && (member.role !== "owner" || perms?.role === "owner");
            return (
              <li key={member.userId} {...kit.part("item")}>
                <span {...kit.part("term")}>{name}</span>
                {member.name !== null && member.email !== null ? <span {...kit.part("detail")}>{member.email}</span> : null}
                {self ? <strong {...kit.part("detail")}>{t("orgs.members.you")}</strong> : null}
                {roles.length > 0 && member.role !== null ? (
                  <MemberRoleForm
                    orgId={p.orgId}
                    userId={member.userId}
                    role={member.role}
                    roles={roles}
                    label={t("orgs.members.roleFor", { name })}
                    onError={p.onError}
                  />
                ) : (
                  <span {...kit.part("detail")}>{member.role === null ? t("orgs.members.noRole") : t(`orgs.roles.${member.role}`)}</span>
                )}
                {removable ? (
                  <InlineConfirm
                    kit={kit}
                    label={t("orgs.members.remove")}
                    ariaLabel={t("orgs.members.removeLabel", { name })}
                    question={t("orgs.members.removeQuestion", { name })}
                    onConfirm={() => remove(member, name)}
                  />
                ) : null}
              </li>
            );
          })}
        </ul>
      ) : null}
      {rows && !members.isDone ? (
        <Button type="button" variant="secondary" disabled={members.isLoading} onClick={members.loadMore} {...kit.part("button")}>
          {t("orgs.members.more")}
        </Button>
      ) : null}
    </Section>
  );
}

// ---------------------------------------------------------------------------------------------

export interface InvitationsListProps extends OrgFormProps {
  orgId: string;
  /** The clock used to show an expired invitation. Default `Date.now`. */
  now?: () => number;
}

/** Pending invitations, to send again or cancel. Hidden, and not read, for someone who cannot invite. */
export function InvitationsList(p: InvitationsListProps) {
  const kit = useOrgKit("orgs-invitations", p);
  const orgs = useOrgActions();
  const perms = useOrgPermissions(p.orgId).data;
  const allowed = allows(perms, "invitation:create") || allows(perms, "invitation:cancel");
  const invitations = useInvitations(allowed ? p.orgId : null);
  const title = useFocusTitle(kit);
  const { t, locale } = kit.ui;
  const { Button } = kit.ui.components;
  if (!allowed) return null;
  const now = (p.now ?? Date.now)();
  const rows = invitations.error ? undefined : invitations.data;

  const resend = (invitation: OrgInvitation) =>
    void kit.run(
      () => orgs.resendInvitation(p.orgId, invitation.invitationId),
      () => kit.say(t("orgs.invitations.resent", { email: invitation.email })),
    );
  const revoke = (invitation: OrgInvitation) =>
    void kit.run(
      () => orgs.revokeInvitation(p.orgId, invitation.invitationId),
      () => {
        kit.say(t("orgs.invitations.revoked", { email: invitation.email }));
        title.focus();
      },
    );

  return (
    <Section kit={kit} titleId={title.id} title={t("orgs.invitations.title")} busy={invitations.isLoading} className={p.className}>
      <LiveState kit={kit} live={invitations} />
      {kit.alert}
      {kit.notice}
      {rows?.length === 0 ? <p {...kit.part("description")}>{t("orgs.invitations.empty")}</p> : null}
      {rows && rows.length > 0 ? (
        <ul aria-labelledby={title.id} {...kit.part("list")}>
          {rows.map((invitation) => {
            const { email } = invitation;
            const date = formatDate(invitation.expiresAt, locale);
            return (
              <li key={invitation.invitationId} {...kit.part("item")}>
                <span {...kit.part("term")}>{email}</span>
                <span {...kit.part("detail")}>{t(`orgs.roles.${invitation.role}`)}</span>
                <span {...kit.part("detail")}>
                  {now >= invitation.expiresAt ? t("orgs.invitations.expired", { date }) : t("orgs.invitations.expires", { date })}
                </span>
                {/* An admin cannot send an owner's invitation again, as they cannot create one. */}
                {allows(perms, "invitation:create") && perms?.assignable.includes(invitation.role) ? (
                  <Button
                    type="button"
                    variant="secondary"
                    disabled={kit.pending}
                    onClick={() => resend(invitation)}
                    aria-label={t("orgs.invitations.resendLabel", { email })}
                    {...kit.part("button")}
                  >
                    {t("orgs.invitations.resend")}
                  </Button>
                ) : null}
                {allows(perms, "invitation:cancel") ? (
                  <InlineConfirm
                    kit={kit}
                    label={t("orgs.invitations.revoke")}
                    ariaLabel={t("orgs.invitations.revokeLabel", { email })}
                    question={t("orgs.invitations.revokeQuestion", { email })}
                    cancelLabel={t("orgs.invitations.keep")}
                    onConfirm={() => revoke(invitation)}
                  />
                ) : null}
              </li>
            );
          })}
        </ul>
      ) : null}
    </Section>
  );
}

// ---------------------------------------------------------------------------------------------

export interface LeaveOrganizationProps extends OrgFormProps {
  orgId: string;
  onLeft?: () => void;
}

/** Leave, after a question. The only owner cannot: the screen says why instead. */
export function LeaveOrganization(p: LeaveOrganizationProps) {
  const kit = useOrgKit("orgs-leave", p);
  const orgs = useOrgActions();
  const perms = useOrgPermissions(p.orgId).data;
  const members = useMembers(perms?.role === "owner" ? p.orgId : null);
  const title = useFocusTitle(kit);
  const [left, setLeft] = useState<string | null>(null);
  const { t } = kit.ui;
  const { Notice } = kit.ui.components;
  const done = left === p.orgId;
  // Once out, `orgs:myPermissions` answers `forbidden`: the notice stays.
  if (!perms && !done) return null;
  const stuck = isOnlyOwner(members.data ?? [], members.isDone);
  const leave = () =>
    void kit.run(
      () => orgs.leave(p.orgId),
      () => {
        setLeft(p.orgId);
        title.focus();
        p.onLeft?.();
      },
    );
  return (
    <Section kit={kit} titleId={title.id} title={t("orgs.leave.title")} className={p.className}>
      {done ? (
        <Notice {...kit.part("notice")}>{t("orgs.leave.done")}</Notice>
      ) : stuck ? (
        <Notice {...kit.part("notice")}>{t("orgs.leave.lastOwner")}</Notice>
      ) : (
        <>
          <p {...kit.part("description")}>{t("orgs.leave.body")}</p>
          {kit.alert}
          <InlineConfirm kit={kit} label={t("orgs.leave.submit")} question={t("orgs.leave.question")} onConfirm={leave} />
        </>
      )}
    </Section>
  );
}

// ---------------------------------------------------------------------------------------------

export interface OrganizationMembersProps extends Omit<MembersListProps, "className"> {
  onLeft?: () => void;
}

/** Members, invite, pending invitations and leave, one under the other. Each one hides what the caller may not do. */
export function OrganizationMembers(p: OrganizationMembersProps) {
  return (
    <>
      <MembersList orgId={p.orgId} currentUserId={p.currentUserId} pageSize={p.pageSize} onError={p.onError} />
      <InviteMemberForm orgId={p.orgId} onError={p.onError} />
      <InvitationsList orgId={p.orgId} onError={p.onError} />
      <LeaveOrganization orgId={p.orgId} onLeft={p.onLeft} onError={p.onError} />
    </>
  );
}
