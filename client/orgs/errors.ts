// Engine and `scenes/orgs/orgs.ts` text → stable code. `errors.test.ts` checks that every
// `throw new Error("…")` in the scene is listed here and that every text here is still in the scene.

export type OrgsErrorCode =
  | "forbidden"
  | "unauthenticated"
  | "user_required"
  | "invalid_name"
  | "invalid_slug"
  | "invalid_email"
  | "invalid_role"
  | "invalid_argument"
  | "slug_taken"
  | "owner_required"
  | "last_owner"
  | "already_member"
  | "already_owner"
  | "not_member"
  | "use_leave"
  | "invitation_pending"
  | "too_many_invitations"
  | "too_many_resends"
  | "invitation_invalid"
  | "invitation_expired"
  | "invitation_used"
  | "email_mismatch"
  | "email_unverified"
  | "org_not_found"
  | "org_too_large"
  | "too_many_orgs"
  | "misconfigured"
  | "network"
  | "unknown";

export const ORGS_ERROR_CODES: readonly OrgsErrorCode[] = Object.freeze([
  "forbidden",
  "unauthenticated",
  "user_required",
  "invalid_name",
  "invalid_slug",
  "invalid_email",
  "invalid_role",
  "invalid_argument",
  "slug_taken",
  "owner_required",
  "last_owner",
  "already_member",
  "already_owner",
  "not_member",
  "use_leave",
  "invitation_pending",
  "too_many_invitations",
  "too_many_resends",
  "invitation_invalid",
  "invitation_expired",
  "invitation_used",
  "email_mismatch",
  "email_unverified",
  "org_not_found",
  "org_too_large",
  "too_many_orgs",
  "misconfigured",
  "network",
  "unknown",
] as const);

/** What `scenes/orgs/orgs.ts` throws, exact text. */
export const ORGS_SCENE_ERRORS: Readonly<Record<string, OrgsErrorCode>> = Object.freeze({
  "orgs.ts replaces members.ts: remove members.ts from the deployment": "misconfigured",
  "tenantId or userId with invalid characters": "invalid_argument",
  "tenantId or userId too long": "invalid_argument",
  'userId must be the tokenIdentifier ("<issuer>|<subject>")': "invalid_argument",
  "invalid name": "invalid_name",
  "invalid slug": "invalid_slug",
  "invalid email": "invalid_email",
  "invalid role": "invalid_role",
  "a user is required": "user_required",
  "no access to this tenant": "forbidden",
  "organization does not exist": "org_not_found",
  "too many organizations": "too_many_orgs",
  "the organization needs at least one owner": "last_owner",
  "slug taken": "slug_taken",
  "organization too large to delete": "org_too_large",
  "not a member of this organization": "not_member",
  "only an owner can grant or change the owner role": "owner_required",
  "to leave, use orgs:leave": "use_leave",
  "already an owner": "already_owner",
  "already a member": "already_member",
  "there is already a pending invitation for that email": "invitation_pending",
  "too many pending invitations": "too_many_invitations",
  "too many resends": "too_many_resends",
  "invalid invitation": "invitation_invalid",
  "invitation expired": "invitation_expired",
  "invitation already used": "invitation_used",
  "the email does not match the invitation": "email_mismatch",
  "email not verified": "email_unverified",
});

/** What the engine answers before the handler runs (the access gate, the session, the registry). */
export const ORGS_ENGINE_ERRORS: Readonly<Record<string, OrgsErrorCode>> = Object.freeze({
  "no access": "forbidden",
  "not authenticated": "unauthenticated",
  NOT_LOGGED_IN: "unauthenticated",
  "token expired": "unauthenticated",
  "invalid token": "unauthenticated",
  disconnected: "network",
});

/** Engine prefixes followed by a name (`function not registered: orgs:x`). */
export const ORGS_ENGINE_PREFIXES: Readonly<Record<string, OrgsErrorCode>> = Object.freeze({
  "function not registered": "misconfigured",
});

export interface OrgsError {
  code: OrgsErrorCode;
  /** The text exactly as received (for an app log; the UI shows the translated code). */
  message: string;
  /** The mutation may have been applied but the response never arrived (`VitralMutationError`). */
  maybeApplied?: boolean;
}

export function orgsErrorCode(message: string): OrgsErrorCode {
  const exact = ORGS_SCENE_ERRORS[message] ?? ORGS_ENGINE_ERRORS[message];
  if (exact) return exact;
  for (const [prefix, code] of Object.entries(ORGS_ENGINE_PREFIXES)) {
    if (message.startsWith(prefix)) return code;
  }
  return "unknown";
}

/** An `Error`, a `VitralMutationError`, or the `onError` text from a subscription. */
export function toOrgsError(error: unknown): OrgsError {
  if (typeof error === "string") return { code: orgsErrorCode(error), message: error };
  const err = error as { message?: unknown; code?: unknown; maybeApplied?: unknown } | null;
  const message = err && typeof err.message === "string" ? err.message : String(error);
  const out: OrgsError = { code: orgsErrorCode(message), message };
  if (err && err.maybeApplied === true) {
    out.maybeApplied = true;
    if (err.code === "disconnected" || err.code === "queue_timeout") out.code = "network";
  } else if (err && (err.code === "queue_full" || err.code === "queue_timeout" || err.code === "session_changed")) {
    out.code = "network";
  }
  return out;
}
