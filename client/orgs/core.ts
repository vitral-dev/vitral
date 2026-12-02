// Core of `@vitral-dev/orgs`: the names in `scenes/orgs/orgs.ts`, the types of their `returns`, roles
// and permissions, and a client on top of `VitralClient` (`subscribe` and `mutation`). No React. It
// takes only types from `@vitral-dev/client` (peer dependency).
import type { Args, Json } from "@vitral-dev/client";
import { toOrgsError, type OrgsError } from "./errors";

export const ORGS_FUNCTIONS = Object.freeze({
  create: "orgs:create",
  mine: "orgs:mine",
  get: "orgs:get",
  myPermissions: "orgs:myPermissions",
  update: "orgs:update",
  delete: "orgs:delete",
  members: "orgs:members",
  setRole: "orgs:setRole",
  removeMember: "orgs:removeMember",
  leave: "orgs:leave",
  transferOwnership: "orgs:transferOwnership",
  invite: "orgs:invite",
  invitations: "orgs:invitations",
  resendInvitation: "orgs:resendInvitation",
  revokeInvitation: "orgs:revokeInvitation",
  invitationPreview: "orgs:invitationPreview",
  acceptInvitation: "orgs:acceptInvitation",
  declineInvitation: "orgs:declineInvitation",
  myInvitations: "orgs:myInvitations",
  audit: "orgs:audit",
} as const);

/**
 * The `internalAction` the app defines to send the invitation email when `scenes/orgs/orgs.ts` is
 * copied into `SCENES_DIR`. Installed as a component (`@vitral-dev/orgs/component`), the app names
 * its own function instead, bound to the `sendInvitation` hook in `vitral.config.ts`.
 */
export const ORGS_SEND_INVITATION = "orgs:sendInvitation";

export type OrgRole = "owner" | "admin" | "member";
export const ORGS_ROLES: readonly OrgRole[] = Object.freeze(["owner", "admin", "member"] as const);

/** The same table as the scene's `ORGS_PERMISSIONS`. The server decides; this is for the UI. */
export const ORGS_PERMISSIONS: Readonly<Record<OrgRole, readonly string[]>> = Object.freeze({
  owner: Object.freeze([
    "organization:update",
    "organization:delete",
    "member:create",
    "member:update",
    "member:delete",
    "invitation:create",
    "invitation:cancel",
    "audit:read",
  ]),
  admin: Object.freeze([
    "organization:update",
    "member:create",
    "member:update",
    "member:delete",
    "invitation:create",
    "invitation:cancel",
    "audit:read",
  ]),
  member: Object.freeze([]),
});

export function isOrgRole(value: unknown): value is OrgRole {
  return typeof value === "string" && (ORGS_ROLES as readonly string[]).includes(value);
}

export function can(role: OrgRole | null | undefined, permission: string): boolean {
  return role != null && ORGS_PERMISSIONS[role].includes(permission);
}

/** What `actor` can assign (or whether it can act on someone with role `target`), matching the scene. */
export function assignableRoles(actor: OrgRole | null | undefined, target?: OrgRole | null): OrgRole[] {
  if (actor === "owner") return [...ORGS_ROLES];
  if (actor !== "admin") return [];
  if (target === "owner") return [];
  return ["admin", "member"];
}

const SLUG_RE = /^[a-z0-9]+(?:-[a-z0-9]+)*$/;

export function isValidSlug(slug: string): boolean {
  return slug.length <= 60 && SLUG_RE.test(slug);
}

/** A slug from the name ("My Team 2" → "my-team-2"). May be empty. */
export function suggestSlug(name: string): string {
  return name
    .normalize("NFKD")
    .replace(/[̀-ͯ]/g, "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 60)
    .replace(/-+$/g, "");
}

// ---------------------------------------------------------------------------------------------
// Types of what the scene returns (its `returns`).

export interface Org {
  orgId: string;
  name: string;
  slug: string;
  role: OrgRole;
}

export interface OrgDetail extends Org {
  createdAt: number;
}

export interface OrgPermissions {
  role: OrgRole;
  permissions: string[];
  assignable: OrgRole[];
}

export interface OrgMember {
  userId: string;
  role: OrgRole | null;
  email: string | null;
  name: string | null;
  createdAt: number | null;
}

export interface Page<T> {
  isDone: boolean;
  continueCursor: string;
  items: T[];
}

export interface OrgInvitation {
  invitationId: string;
  email: string;
  role: OrgRole;
  inviterName: string | null;
  createdAt: number;
  expiresAt: number;
  sends: number;
}

export interface MyInvitation {
  orgId: string;
  invitationId: string;
  orgName: string | null;
  role: OrgRole;
  inviterName: string | null;
  expiresAt: number;
}

export interface InvitationPreview {
  orgName: string | null;
  role: OrgRole;
  inviterName: string | null;
  /** A query does not look at the clock: whoever displays it compares with `Date.now()`. */
  expiresAt: number;
  status: "pending" | "accepted" | "declined" | "revoked" | "expired";
  emailMatches: boolean;
}

export interface AuditEntry {
  id: string;
  action: string;
  actorUserId: string;
  targetType: string;
  targetId: string;
  metadata: Json;
  createdAt: number;
}

/** What identifies an invitation: it comes from the email link. */
export interface InvitationRef {
  orgId: string;
  invitationId: string;
  token: string;
}

/**
 * Reads `…/invitation/{orgId}/{invitationId}#{token}` (the shape from the scene's README). The secret
 * is in the fragment: it never reaches the app's server or a `Referer`. `null` if it does not have that shape.
 */
export function invitationRefFromUrl(href: string): InvitationRef | null {
  let url: URL;
  try {
    url = new URL(href, "http://localhost");
  } catch {
    return null;
  }
  const parts = url.pathname.split("/").filter(Boolean);
  const at = parts.lastIndexOf("invitation");
  if (at < 0 || parts.length !== at + 3) return null;
  const token = url.hash.replace(/^#/, "");
  let orgId: string;
  let invitationId: string;
  try {
    orgId = decodeURIComponent(parts[at + 1]);
    invitationId = decodeURIComponent(parts[at + 2]);
  } catch {
    return null;
  }
  if (!orgId || !invitationId || !/^[0-9A-Z]{32}$/.test(token)) return null;
  return { orgId, invitationId, token };
}

// ---------------------------------------------------------------------------------------------
// Client

/** The part of `VitralClient` it uses. */
export interface OrgsTransport {
  subscribe(
    fn: string,
    args: Args,
    onResult: (result: Json, commit: number) => void,
    onError?: (message: string) => void,
  ): () => void;
  mutation(fn: string, args: Args, opts?: { idempotencyKey?: string }): Promise<Json>;
}

export type OrgsResult<T> = { ok: true; value: T } | { ok: false; error: OrgsError };

export type Unsubscribe = () => void;
export type OnValue<T> = (value: T) => void;
export type OnError = (error: OrgsError) => void;

export interface PageArgs {
  numItems?: number;
  cursor?: string;
}

export interface OrgsClient {
  readonly transport: OrgsTransport;
  watchMine(onValue: OnValue<Org[]>, onError?: OnError): Unsubscribe;
  watchOrg(orgId: string, onValue: OnValue<OrgDetail>, onError?: OnError): Unsubscribe;
  watchPermissions(orgId: string, onValue: OnValue<OrgPermissions>, onError?: OnError): Unsubscribe;
  watchMembers(orgId: string, page: PageArgs, onValue: OnValue<Page<OrgMember>>, onError?: OnError): Unsubscribe;
  watchInvitations(orgId: string, onValue: OnValue<OrgInvitation[]>, onError?: OnError): Unsubscribe;
  watchMyInvitations(onValue: OnValue<MyInvitation[]>, onError?: OnError): Unsubscribe;
  watchPreview(ref: InvitationRef, onValue: OnValue<InvitationPreview>, onError?: OnError): Unsubscribe;
  watchAudit(orgId: string, page: PageArgs, onValue: OnValue<Page<AuditEntry>>, onError?: OnError): Unsubscribe;
  create(input: { name: string; slug: string }): Promise<OrgsResult<{ orgId: string; slug: string }>>;
  update(orgId: string, input: { name?: string; slug?: string }): Promise<OrgsResult<{ orgId: string; name: string; slug: string }>>;
  deleteOrg(orgId: string): Promise<OrgsResult<{ deleted: boolean; members: number }>>;
  setRole(orgId: string, userId: string, role: OrgRole): Promise<OrgsResult<{ userId: string; role: OrgRole; changed: boolean }>>;
  removeMember(orgId: string, userId: string): Promise<OrgsResult<{ removed: boolean }>>;
  leave(orgId: string): Promise<OrgsResult<{ left: boolean }>>;
  transferOwnership(orgId: string, userId: string): Promise<OrgsResult<{ userId: string; role: OrgRole }>>;
  invite(orgId: string, email: string, role: OrgRole): Promise<OrgsResult<{ invitationId: string; expiresAt: number }>>;
  resendInvitation(orgId: string, invitationId: string): Promise<OrgsResult<{ invitationId: string; expiresAt: number }>>;
  revokeInvitation(orgId: string, invitationId: string): Promise<OrgsResult<{ revoked: boolean }>>;
  acceptInvitation(ref: InvitationRef): Promise<OrgsResult<{ orgId: string; role: OrgRole }>>;
  declineInvitation(orgId: string, invitationId: string): Promise<OrgsResult<{ declined: boolean }>>;
}

function pageArgs(page: PageArgs): Args {
  const out: Args = {};
  if (page.numItems !== undefined) out.numItems = page.numItems;
  if (page.cursor !== undefined) out.cursor = page.cursor;
  return out;
}

export function createOrgsClient(transport: OrgsTransport): OrgsClient {
  const F = ORGS_FUNCTIONS;

  function watch<T>(fn: string, args: Args, onValue: OnValue<T>, onError?: OnError, map?: (raw: Json) => T): Unsubscribe {
    return transport.subscribe(
      fn,
      args,
      (result) => onValue(map ? map(result) : (result as unknown as T)),
      (message) => onError?.(toOrgsError(message)),
    );
  }

  async function run<T>(fn: string, args: Args): Promise<OrgsResult<T>> {
    try {
      const value = await transport.mutation(fn, args);
      return { ok: true, value: value as unknown as T };
    } catch (error) {
      return { ok: false, error: toOrgsError(error) };
    }
  }

  const membersPage = (raw: Json): Page<OrgMember> => {
    const r = raw as unknown as { members: OrgMember[]; isDone: boolean; continueCursor: string };
    return { items: r.members, isDone: r.isDone, continueCursor: r.continueCursor };
  };
  const auditPage = (raw: Json): Page<AuditEntry> => {
    const r = raw as unknown as { entries: AuditEntry[]; isDone: boolean; continueCursor: string };
    return { items: r.entries, isDone: r.isDone, continueCursor: r.continueCursor };
  };

  return {
    transport,
    watchMine: (onValue, onError) => watch(F.mine, {}, onValue, onError),
    watchOrg: (orgId, onValue, onError) => watch(F.get, { tenantId: orgId }, onValue, onError),
    watchPermissions: (orgId, onValue, onError) => watch(F.myPermissions, { tenantId: orgId }, onValue, onError),
    watchMembers: (orgId, page, onValue, onError) =>
      watch(F.members, { tenantId: orgId, ...pageArgs(page) }, onValue, onError, membersPage),
    watchInvitations: (orgId, onValue, onError) => watch(F.invitations, { tenantId: orgId }, onValue, onError),
    watchMyInvitations: (onValue, onError) => watch(F.myInvitations, {}, onValue, onError),
    watchPreview: (ref, onValue, onError) =>
      watch(F.invitationPreview, { tenantId: ref.orgId, invitationId: ref.invitationId, token: ref.token }, onValue, onError),
    watchAudit: (orgId, page, onValue, onError) =>
      watch(F.audit, { tenantId: orgId, ...pageArgs(page) }, onValue, onError, auditPage),
    create: (input) => run(F.create, { name: input.name, slug: input.slug }),
    update: (orgId, input) => {
      const args: Args = { tenantId: orgId };
      if (input.name !== undefined) args.name = input.name;
      if (input.slug !== undefined) args.slug = input.slug;
      return run(F.update, args);
    },
    deleteOrg: (orgId) => run(F.delete, { tenantId: orgId }),
    setRole: (orgId, userId, role) => run(F.setRole, { tenantId: orgId, userId, role }),
    removeMember: (orgId, userId) => run(F.removeMember, { tenantId: orgId, userId }),
    leave: (orgId) => run(F.leave, { tenantId: orgId }),
    transferOwnership: (orgId, userId) => run(F.transferOwnership, { tenantId: orgId, userId }),
    invite: (orgId, email, role) => run(F.invite, { tenantId: orgId, email, role }),
    resendInvitation: (orgId, invitationId) => run(F.resendInvitation, { tenantId: orgId, invitationId }),
    revokeInvitation: (orgId, invitationId) => run(F.revokeInvitation, { tenantId: orgId, invitationId }),
    acceptInvitation: (ref) =>
      run(F.acceptInvitation, { tenantId: ref.orgId, invitationId: ref.invitationId, token: ref.token }),
    declineInvitation: (orgId, invitationId) => run(F.declineInvitation, { tenantId: orgId, invitationId }),
  };
}
