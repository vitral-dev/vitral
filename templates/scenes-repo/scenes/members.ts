// Per-tenant memberships: the `members` table that `ctx.auth.requireMember` reads.
// Contract in docs/operations/members.md.
//
// - A member is { id, tenantId, userId: tokenIdentifier ("<iss>|<sub>"), role, createdAt, addedBy }.
//   There is one row per (tenantId, userId): `id` is built from both with encodeURIComponent, so it
//   does not collide across tenants and a repeated add does not duplicate (the engine rejects the
//   repeated id).
// - Managing members (`memberAdd`, `memberRemove`, `memberSetRole`): only a server key for the WHOLE
//   project or a user whose `role` in that tenant has the `admin` token (`membersRequireAdmin`).
//   `role` is read as comma-separated tokens, same as `requireMember`: "admin,member" is
//   admin; "admin, owner" is not `owner`; `owner` alone does not manage.
//   A key scoped to a tenant does not manage members, not even in its own tenant: otherwise
//   whoever holds it could appoint admins who stay valid after the key is revoked. Neither can a
//   member without that role, a non-member, a job, or an action. Nobody can add themselves to a
//   tenant they do not manage: the first admin is created with a project key (see the doc).
// - Any member of the tenant can see `membersList` (and so can a key scoped to it).
// - Every function declares `access` (`{ role: ["admin"] }` for the three mutations, not `"admin"`:
//   an `owner` does not manage members; `"member"` for the list). The handler repeats the guard.
// - All scenes in a deployment share one namespace: everything this one declares at file level
//   has the `members*` / `MEMBERS_*` prefix. The registered function names do not change.
// - A user cannot leave the tenant without an admin: removing or demoting the last admin fails.
//   A project key can (it can create an admin again).

const MEMBERS_ADMIN = { role: "admin" };
const MEMBERS_DEFAULT_ROLE = "member";
const MEMBERS_ROLE_RE = /^[A-Za-z0-9_.:-]{1,64}$/;
const MEMBERS_MAX_USER_ID = 512;
const MEMBERS_MAX_TENANT_ID = 256;
// The id holds the encoded tenant and user (up to 6× for non-ASCII); with this cap, the
// `by_tenant_user` key (tenant + userId + id) fits in one engine index entry.
const MEMBERS_MAX_ROW_ID = 1024;
const MEMBERS_DEFAULT_PAGE = 200;

// Does `role` have that token? Same rule as `requireMember(t, { role })`: `split(",")` without `trim`,
// exact token. An empty or non-string `role` has no tokens. The console stores several roles
// in one string ("admin,member") and the sync copies it as is.
function membersHasRole(role, wanted) {
  return typeof role === "string" && role.split(",").includes(wanted);
}

defineTable(
  "members",
  { userId: v.string(), role: v.optional(v.string()), createdAt: v.optional(v.number()), addedBy: v.optional(v.string()) },
  { strict: false },
);
index("members", "by_tenant_user", ["tenantId", "userId"]);
index("members", "by_tenant_role", ["tenantId", "role"]);

function membersRowId(tenantId, userId) {
  let id;
  try {
    id = `${encodeURIComponent(tenantId)}:${encodeURIComponent(userId)}`;
  } catch (_) {
    throw new Error("tenantId or userId with invalid characters");
  }
  if (id.length > MEMBERS_MAX_ROW_ID) throw new Error("tenantId or userId too long");
  return id;
}

// Only a project-wide key or an `admin` of that tenant. `requireMember` lets a key scoped to
// that tenant through; this does not.
async function membersRequireAdmin(ctx, tenantId) {
  const key = ctx.auth.serverKey();
  if (key !== null && key.tenantId !== null) throw new Error("no access to this tenant");
  await ctx.auth.requireMember(tenantId, MEMBERS_ADMIN);
  if (tenantId.length > MEMBERS_MAX_TENANT_ID) throw new Error("tenantId too long");
}

function membersCheckUserId(userId) {
  // An identity's tokenIdentifier is always "<iss>|<sub>": anything else would never match.
  if (typeof userId !== "string" || userId.length > MEMBERS_MAX_USER_ID || !userId.includes("|") || userId !== userId.trim()) {
    throw new Error("userId must be the tokenIdentifier (\"<issuer>|<subject>\")");
  }
  return userId;
}

function membersCheckRole(role) {
  if (typeof role !== "string" || !MEMBERS_ROLE_RE.test(role)) throw new Error("invalid role");
  return role;
}

// Every row for that pair, as requireMember sees them (in case an app created another with a different id).
async function membersRowsOf(ctx, tenantId, userId) {
  return await ctx.db.query("members").where({ tenantId, userId }).list();
}

// A user cannot leave the tenant without an admin. The read goes through the index, so the engine's
// optimistic concurrency control sees that tenant's admin range. An admin with a compound role
// ("admin,member", from the console sync) is not in that exact range: if there is no other exact
// `admin`, the tenant is scanned page by page for another user with the token.
async function membersAssertAnotherAdmin(ctx, tenantId, userId) {
  const key = ctx.auth.serverKey();
  if (key !== null && key.tenantId === null) return;
  const other = await ctx.db
    .query("members")
    .withIndex("by_tenant_role", (q) => q.eq("tenantId", tenantId).eq("role", "admin"))
    .filter((q) => q.neq(q.field("userId"), userId))
    .first();
  if (other !== null) return;
  let cursor = null;
  for (;;) {
    const res = await ctx.db
      .query("members")
      .withIndex("by_tenant_user", (q) => q.eq("tenantId", tenantId))
      .paginate({ numItems: 200, cursor });
    if (res.page.some((row) => row.userId !== userId && membersHasRole(row.role, "admin"))) return;
    if (res.isDone) break;
    cursor = res.continueCursor;
  }
  throw new Error("cannot remove the tenant's last admin");
}

async function membersApplyRole(ctx, tenantId, userId, rows, role) {
  const stale = rows.filter((row) => row.role !== role);
  if (stale.length === 0) return;
  if (role !== "admin" && stale.some((row) => membersHasRole(row.role, "admin"))) await membersAssertAnotherAdmin(ctx, tenantId, userId);
  for (const row of stale) await ctx.db.patch("members", row.id, { role }, { tenantId });
}

async function membersCallerName(ctx) {
  const me = await ctx.auth.getUserIdentity();
  return me === null ? "server" : me.tokenIdentifier;
}

// Idempotent add. If the user is already a member, no new row is created: with `role` it changes the role, without `role` it leaves it as is.
mutation("memberAdd", {
  args: { tenantId: v.string(), userId: v.string(), role: v.optional(v.string()) },
  access: { role: ["admin"] },
  handler: async (ctx, args) => {
    await membersRequireAdmin(ctx, args.tenantId);
    const userId = membersCheckUserId(args.userId);
    const role = args.role === undefined ? undefined : membersCheckRole(args.role);
    const rows = await membersRowsOf(ctx, args.tenantId, userId);
    if (rows.length === 0) {
      const doc = {
        id: membersRowId(args.tenantId, userId),
        tenantId: args.tenantId,
        userId,
        role: role === undefined ? MEMBERS_DEFAULT_ROLE : role,
        createdAt: ctx.now(),
        addedBy: await membersCallerName(ctx),
      };
      await ctx.db.insert("members", doc);
      return { id: doc.id, userId, role: doc.role, created: true };
    }
    if (role !== undefined) await membersApplyRole(ctx, args.tenantId, userId, rows, role);
    return { id: rows[0].id, userId, role: role === undefined ? rows[0].role ?? null : role, created: false };
  },
});

// Changes the role of an existing member.
mutation("memberSetRole", {
  args: { tenantId: v.string(), userId: v.string(), role: v.string() },
  access: { role: ["admin"] },
  handler: async (ctx, args) => {
    await membersRequireAdmin(ctx, args.tenantId);
    const userId = membersCheckUserId(args.userId);
    const role = membersCheckRole(args.role);
    const rows = await membersRowsOf(ctx, args.tenantId, userId);
    if (rows.length === 0) throw new Error("not a member of this tenant");
    await membersApplyRole(ctx, args.tenantId, userId, rows, role);
    return { id: rows[0].id, userId, role };
  },
});

// Removes the member. Idempotent: someone who was not a member gives `removed: false`.
mutation("memberRemove", {
  args: { tenantId: v.string(), userId: v.string() },
  access: { role: ["admin"] },
  handler: async (ctx, args) => {
    await membersRequireAdmin(ctx, args.tenantId);
    const userId = membersCheckUserId(args.userId);
    const rows = await membersRowsOf(ctx, args.tenantId, userId);
    if (rows.length === 0) return { removed: false };
    if (rows.some((row) => membersHasRole(row.role, "admin"))) await membersAssertAnotherAdmin(ctx, args.tenantId, userId);
    for (const row of rows) await ctx.db.delete("members", row.id, { tenantId: args.tenantId });
    return { removed: true };
  },
});

// The tenant's members, paginated (`numItems` ≤ 1000). Visible to any member (and to a key scoped
// to that tenant or to the whole project).
query("membersList", {
  args: { tenantId: v.string(), numItems: v.optional(v.number()), cursor: v.optional(v.string()) },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const numItems = Math.min(1000, Math.max(1, Math.floor(args.numItems ?? MEMBERS_DEFAULT_PAGE)));
    const res = await ctx.db
      .query("members")
      .withIndex("by_tenant_user", (q) => q.eq("tenantId", args.tenantId))
      .paginate({ numItems, cursor: args.cursor ?? null });
    return {
      members: res.page.map((row) => ({
        id: row.id,
        userId: row.userId,
        role: row.role ?? null,
        createdAt: row.createdAt ?? null,
      })),
      isDone: res.isDone,
      continueCursor: res.continueCursor,
    };
  },
});
