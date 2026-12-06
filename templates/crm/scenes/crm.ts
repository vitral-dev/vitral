// CRM template: companies, contacts, deals by stage, notes and tasks for a team (`tenantId` = the team).
// Copy this file next to `members.ts` in the scenes folder of a scenes repo (see README.md).
//
// - Public functions take `access: "member"` (read and write) or `{ role: ["admin"] }` (delete and
//   reassign), and repeat that guard in the handler with `ctx.auth.requireMember`.
// - Every read is an index range or an equality `where` that starts with `tenantId`; every index
//   starts with `tenantId`; every read of one row by id passes `{ tenantId }`.
// - No `Date` and no `Math.random`: times come from `ctx.now()`, ids from `ctx.newId()`.
// - The stages are a fixed list (CRM_STAGES), not a table: a stage per tenant would need its own
//   table, an order field and a way to move deals out of a deleted stage.
// - Every name this file declares at file level has the `crm` / `CRM_` prefix: all scenes of a
//   deployment share one namespace.

const CRM_STAGES = ["lead", "qualified", "proposal", "won", "lost"];
const CRM_ADMIN_ROLES = ["admin"];
const CRM_DEFAULT_LIMIT = 100;
const CRM_MAX_LIMIT = 200;
const CRM_MAX_NAME = 200;
const CRM_MAX_NOTE = 5000;
// Rows one `crmPurge` run deletes before it schedules itself again.
const CRM_PURGE_BATCH = 100;
// Tasks one `crmTaskSweep` run marks overdue before it schedules itself again.
const CRM_SWEEP_BATCH = 100;
// A task's `dueAt` is within ten years of now (a wild value would make the job's run time invalid).
const CRM_MAX_DUE_MS = 10 * 365 * 86_400_000;
// A sweep is never scheduled further ahead than this, so a job left in the queue runs (and leaves it)
// within a day, however far away the team's next task is.
const CRM_SWEEP_HORIZON_MS = 86_400_000;
// A sweep that is this late is taken as lost (see `crmSweepBy`).
const CRM_SWEEP_LOST_MS = 15 * 60_000;

const crmNullableString = v.union(v.string(), v.null());

defineTable("crm_companies", { name: v.string(), website: crmNullableString, createdAt: v.number() });
defineTable("crm_contacts", {
  name: v.string(),
  email: crmNullableString,
  phone: crmNullableString,
  companyId: crmNullableString,
  ownerId: crmNullableString,
  createdAt: v.number(),
});
defineTable("crm_deals", {
  title: v.string(),
  contactId: v.string(),
  stage: v.string(),
  amountCents: v.number(),
  ownerId: crmNullableString,
  createdAt: v.number(),
  movedAt: v.number(),
});
defineTable("crm_notes", {
  text: v.string(),
  contactId: v.string(),
  dealId: crmNullableString,
  authorId: crmNullableString,
  createdAt: v.number(),
});
defineTable("crm_tasks", {
  title: v.string(),
  // "open" -> "overdue" (by crmTaskSweep, after the due time) -> "done" (by crmTaskComplete).
  status: v.string(),
  dueAt: v.number(),
  contactId: crmNullableString,
  dealId: crmNullableString,
  ownerId: crmNullableString,
  createdAt: v.number(),
  doneAt: v.union(v.number(), v.null()),
});
// One row per team: the run time of the team's pending sweep job (`crmTaskSweep`), or null.
defineTable("crm_sweeps", { nextAt: v.union(v.number(), v.null()) });

index("crm_companies", "by_tenant_name", ["tenantId", "name"]);
index("crm_contacts", "by_tenant_name", ["tenantId", "name"]);
index("crm_contacts", "by_tenant_company", ["tenantId", "companyId", "name"]);
// One board column: the deals of a stage, ordered by when they entered it.
index("crm_deals", "by_tenant_stage", ["tenantId", "stage", "movedAt"]);
index("crm_deals", "by_tenant_contact", ["tenantId", "contactId", "createdAt"]);
index("crm_notes", "by_tenant_contact", ["tenantId", "contactId", "createdAt"]);
index("crm_notes", "by_tenant_deal", ["tenantId", "dealId", "createdAt"]);
index("crm_tasks", "by_tenant_status_due", ["tenantId", "status", "dueAt"]);
index("crm_tasks", "by_tenant_contact", ["tenantId", "contactId", "createdAt"]);
index("crm_tasks", "by_tenant_deal", ["tenantId", "dealId", "createdAt"]);
index("crm_sweeps", "by_tenant", ["tenantId"]);

// ---- helpers ------------------------------------------------------------------------------------

async function crmRequireMember(ctx, tenantId) {
  await ctx.auth.requireMember(tenantId);
}

// `{ role }` does not let a key scoped to a tenant through; the project key and a user with the
// `admin` token do.
async function crmRequireAdmin(ctx, tenantId) {
  await ctx.auth.requireMember(tenantId, { role: CRM_ADMIN_ROLES });
}

// The caller's tokenIdentifier, or null for a server key.
async function crmCaller(ctx) {
  const me = await ctx.auth.getUserIdentity();
  return me === null ? null : me.tokenIdentifier;
}

function crmLimit(limit) {
  if (limit === undefined) return CRM_DEFAULT_LIMIT;
  return Math.min(CRM_MAX_LIMIT, Math.max(1, Math.floor(limit)));
}

function crmText(value, label, max) {
  if (typeof value !== "string") throw new Error(`${label} must be text`);
  const text = value.trim();
  if (text === "") throw new Error(`${label} is required`);
  if (text.length > max) throw new Error(`${label} is longer than ${max} characters`);
  return text;
}

function crmOptionalText(value, label, max) {
  return value === undefined || value === null || value.trim() === "" ? null : crmText(value, label, max);
}

function crmStage(stage) {
  if (!CRM_STAGES.includes(stage)) throw new Error(`stage must be one of ${CRM_STAGES.join(", ")}`);
  return stage;
}

function crmAmount(amountCents) {
  if (!Number.isInteger(amountCents) || amountCents < 0) throw new Error("amountCents must be a whole number of cents, 0 or more");
  return amountCents;
}

// One row by id, in this tenant: another tenant's row reads as missing.
async function crmGet(ctx, table, id, tenantId, label) {
  const row = await ctx.db.get(table, id, { tenantId });
  if (row === null) throw new Error(`${label} not found`);
  return row;
}

// A user who may own a contact, deal or task: a row in `members` (the same read `requireMember` does).
async function crmCheckOwner(ctx, tenantId, ownerId) {
  const row = await ctx.db.query("members").where({ tenantId, userId: ownerId }).first();
  if (row === null) throw new Error("the new owner is not a member of this team");
}

// ---- the sweep: one pending job per team, not one per task ---------------------------------------
//
// Every job in the queue, pending or running, counts against the team's `jobsQueued` limit (10 000 by
// default), even a job due in a year; past it, scheduling fails with `QueueFull` and the whole
// mutation is rolled back. A job per task would let a team with 10 000 future tasks no longer create
// tasks, nor delete contacts and deals (those schedule `crmPurge`). So `crm_sweeps` records when the
// team's next sweep is due, and a task only schedules a job when it falls due before that.
// A job cannot be cancelled: the one a new, earlier task makes stays in the queue and finds nothing
// to do when its time comes. To keep those leftovers few, a sweep is never scheduled more than
// CRM_SWEEP_HORIZON_MS (one day) ahead: a team whose next task is a year away has a sweep each day,
// and every leftover job runs out within a day.
// A job that fails for good (the engine gives up after four attempts, for example when the function
// was missing during a deploy) would leave `nextAt` in the past and stop every later sweep. So a
// `nextAt` more than CRM_SWEEP_LOST_MS in the past is taken as lost and replaced; the lost job, if it
// ever runs, sees `nextAt !== args.at` and does nothing.

async function crmSweepState(ctx, tenantId) {
  return await ctx.db.query("crm_sweeps").withIndex("by_tenant", (q) => q.eq("tenantId", tenantId)).first();
}

// Records that a sweep runs at `at` (at most a day from now) and schedules it, unless one is already
// due at that time or earlier.
async function crmSweepBy(ctx, tenantId, at) {
  const state = await crmSweepState(ctx, tenantId);
  const now = ctx.now();
  const when = Math.min(at, now + CRM_SWEEP_HORIZON_MS);
  const pending = state !== null && state.nextAt !== null && state.nextAt >= now - CRM_SWEEP_LOST_MS;
  if (pending && state.nextAt <= when) return;
  if (state === null) await ctx.db.insert("crm_sweeps", { id: ctx.newId(), tenantId, nextAt: when });
  else await ctx.db.patch("crm_sweeps", state.id, { nextAt: when }, { tenantId });
  // A scheduled mutation ignores `idempotencyKey` (only actions keep it): the job is safe to run
  // twice because it only acts on `crm_sweeps.nextAt` and on tasks still "open".
  await ctx.scheduler.runAt(when, "crmTaskSweep", { tenantId, at: when });
}

// ---- reads (what a board screen subscribes to) --------------------------------------------------

query("crmCompaniesList", {
  args: { tenantId: v.string(), limit: v.optional(v.number()) },
  access: "member",
  handler: async (ctx, args) => {
    await crmRequireMember(ctx, args.tenantId);
    return await ctx.db
      .query("crm_companies")
      .withIndex("by_tenant_name", (q) => q.eq("tenantId", args.tenantId))
      .take(crmLimit(args.limit))
      .list();
  },
});

// All contacts by name, or the contacts of one company.
query("crmContactsList", {
  args: { tenantId: v.string(), companyId: v.optional(v.string()), limit: v.optional(v.number()) },
  access: "member",
  handler: async (ctx, args) => {
    await crmRequireMember(ctx, args.tenantId);
    if (args.companyId !== undefined) {
      return await ctx.db
        .query("crm_contacts")
        .withIndex("by_tenant_company", (q) => q.eq("tenantId", args.tenantId).eq("companyId", args.companyId))
        .take(crmLimit(args.limit))
        .list();
    }
    return await ctx.db
      .query("crm_contacts")
      .withIndex("by_tenant_name", (q) => q.eq("tenantId", args.tenantId))
      .take(crmLimit(args.limit))
      .list();
  },
});

query("crmContactGet", {
  args: { tenantId: v.string(), contactId: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await crmRequireMember(ctx, args.tenantId);
    return await ctx.db.get("crm_contacts", args.contactId, { tenantId: args.tenantId });
  },
});

// One board column: the deals in `stage`, the ones that entered it last first. A deal that moves
// from "lead" to "qualified" changes only the results of those two columns.
query("crmDealsByStage", {
  args: { tenantId: v.string(), stage: v.string(), limit: v.optional(v.number()) },
  access: "member",
  handler: async (ctx, args) => {
    await crmRequireMember(ctx, args.tenantId);
    return await ctx.db
      .query("crm_deals")
      .withIndex("by_tenant_stage", (q) => q.eq("tenantId", args.tenantId).eq("stage", crmStage(args.stage)))
      .order("desc")
      .take(crmLimit(args.limit))
      .list();
  },
});

query("crmDealNotes", {
  args: { tenantId: v.string(), dealId: v.string(), limit: v.optional(v.number()) },
  access: "member",
  handler: async (ctx, args) => {
    await crmRequireMember(ctx, args.tenantId);
    return await ctx.db
      .query("crm_notes")
      .withIndex("by_tenant_deal", (q) => q.eq("tenantId", args.tenantId).eq("dealId", args.dealId))
      .order("desc")
      .take(crmLimit(args.limit))
      .list();
  },
});

// A contact's timeline, newest first: its notes (the notes on its deals too) and its tasks. A query
// has no clock, so "overdue" is the task's `status`, which `crmTaskMarkOverdue` sets.
query("crmContactTimeline", {
  args: { tenantId: v.string(), contactId: v.string(), limit: v.optional(v.number()) },
  access: "member",
  handler: async (ctx, args) => {
    await crmRequireMember(ctx, args.tenantId);
    const limit = crmLimit(args.limit);
    const notes = await ctx.db
      .query("crm_notes")
      .withIndex("by_tenant_contact", (q) => q.eq("tenantId", args.tenantId).eq("contactId", args.contactId))
      .order("desc")
      .take(limit)
      .list();
    const tasks = await ctx.db
      .query("crm_tasks")
      .withIndex("by_tenant_contact", (q) => q.eq("tenantId", args.tenantId).eq("contactId", args.contactId))
      .order("desc")
      .take(limit)
      .list();
    const items = [
      ...notes.map((n) => ({ kind: "note", id: n.id, at: n.createdAt, text: n.text, dealId: n.dealId, authorId: n.authorId })),
      ...tasks.map((t) => ({ kind: "task", id: t.id, at: t.createdAt, title: t.title, status: t.status, dueAt: t.dueAt, dealId: t.dealId })),
    ];
    items.sort((a, b) => b.at - a.at);
    return items.slice(0, limit);
  },
});

// The tasks to act on: overdue first, then open, each by due time. Two index ranges, one per status.
query("crmTasksDue", {
  args: { tenantId: v.string(), limit: v.optional(v.number()) },
  access: "member",
  handler: async (ctx, args) => {
    await crmRequireMember(ctx, args.tenantId);
    const limit = crmLimit(args.limit);
    const overdue = await ctx.db
      .query("crm_tasks")
      .withIndex("by_tenant_status_due", (q) => q.eq("tenantId", args.tenantId).eq("status", "overdue"))
      .take(limit)
      .list();
    const open = await ctx.db
      .query("crm_tasks")
      .withIndex("by_tenant_status_due", (q) => q.eq("tenantId", args.tenantId).eq("status", "open"))
      .take(limit)
      .list();
    return { overdue, open };
  },
});

// ---- writes: any member -------------------------------------------------------------------------

mutation("crmCompanyCreate", {
  args: { tenantId: v.string(), name: v.string(), website: v.optional(v.string()) },
  access: "member",
  handler: async (ctx, args) => {
    await crmRequireMember(ctx, args.tenantId);
    const id = ctx.newId();
    await ctx.db.insert("crm_companies", {
      id,
      tenantId: args.tenantId,
      name: crmText(args.name, "name", CRM_MAX_NAME),
      website: crmOptionalText(args.website, "website", CRM_MAX_NAME),
      createdAt: ctx.now(),
    });
    return { id };
  },
});

mutation("crmContactCreate", {
  args: {
    tenantId: v.string(),
    name: v.string(),
    email: v.optional(v.string()),
    phone: v.optional(v.string()),
    companyId: v.optional(v.string()),
  },
  access: "member",
  handler: async (ctx, args) => {
    await crmRequireMember(ctx, args.tenantId);
    if (args.companyId !== undefined) await crmGet(ctx, "crm_companies", args.companyId, args.tenantId, "company");
    const id = ctx.newId();
    await ctx.db.insert("crm_contacts", {
      id,
      tenantId: args.tenantId,
      name: crmText(args.name, "name", CRM_MAX_NAME),
      email: crmOptionalText(args.email, "email", CRM_MAX_NAME),
      phone: crmOptionalText(args.phone, "phone", CRM_MAX_NAME),
      companyId: args.companyId ?? null,
      ownerId: await crmCaller(ctx),
      createdAt: ctx.now(),
    });
    return { id };
  },
});

mutation("crmContactUpdate", {
  args: {
    tenantId: v.string(),
    contactId: v.string(),
    name: v.optional(v.string()),
    email: v.optional(v.string()),
    phone: v.optional(v.string()),
    // A company id sets the company; null clears it.
    companyId: v.optional(v.union(v.string(), v.null())),
  },
  access: "member",
  handler: async (ctx, args) => {
    await crmRequireMember(ctx, args.tenantId);
    await crmGet(ctx, "crm_contacts", args.contactId, args.tenantId, "contact");
    const fields = {};
    if (args.name !== undefined) fields.name = crmText(args.name, "name", CRM_MAX_NAME);
    if (args.email !== undefined) fields.email = crmOptionalText(args.email, "email", CRM_MAX_NAME);
    if (args.phone !== undefined) fields.phone = crmOptionalText(args.phone, "phone", CRM_MAX_NAME);
    if (args.companyId !== undefined) {
      if (args.companyId !== null) await crmGet(ctx, "crm_companies", args.companyId, args.tenantId, "company");
      fields.companyId = args.companyId;
    }
    await ctx.db.patch("crm_contacts", args.contactId, fields, { tenantId: args.tenantId });
    return null;
  },
});

mutation("crmDealCreate", {
  args: {
    tenantId: v.string(),
    title: v.string(),
    contactId: v.string(),
    amountCents: v.optional(v.number()),
    stage: v.optional(v.string()),
  },
  access: "member",
  handler: async (ctx, args) => {
    await crmRequireMember(ctx, args.tenantId);
    await crmGet(ctx, "crm_contacts", args.contactId, args.tenantId, "contact");
    const now = ctx.now();
    const id = ctx.newId();
    await ctx.db.insert("crm_deals", {
      id,
      tenantId: args.tenantId,
      title: crmText(args.title, "title", CRM_MAX_NAME),
      contactId: args.contactId,
      stage: crmStage(args.stage ?? CRM_STAGES[0]),
      amountCents: crmAmount(args.amountCents ?? 0),
      ownerId: await crmCaller(ctx),
      createdAt: now,
      movedAt: now,
    });
    return { id };
  },
});

mutation("crmDealMove", {
  args: { tenantId: v.string(), dealId: v.string(), stage: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await crmRequireMember(ctx, args.tenantId);
    const stage = crmStage(args.stage);
    const deal = await crmGet(ctx, "crm_deals", args.dealId, args.tenantId, "deal");
    if (deal.stage === stage) return { moved: false };
    await ctx.db.patch("crm_deals", args.dealId, { stage, movedAt: ctx.now() }, { tenantId: args.tenantId });
    return { moved: true };
  },
});

// A note on a contact, or on a deal (it is stored with the deal's contact, so it shows in that
// contact's timeline too).
mutation("crmNoteAdd", {
  args: { tenantId: v.string(), text: v.string(), contactId: v.optional(v.string()), dealId: v.optional(v.string()) },
  access: "member",
  handler: async (ctx, args) => {
    await crmRequireMember(ctx, args.tenantId);
    const text = crmText(args.text, "text", CRM_MAX_NOTE);
    let contactId = args.contactId;
    if (args.dealId !== undefined) {
      const deal = await crmGet(ctx, "crm_deals", args.dealId, args.tenantId, "deal");
      if (contactId !== undefined && contactId !== deal.contactId) throw new Error("the deal belongs to another contact");
      contactId = deal.contactId;
    } else if (contactId !== undefined) {
      await crmGet(ctx, "crm_contacts", contactId, args.tenantId, "contact");
    } else {
      throw new Error("a note needs a contactId or a dealId");
    }
    const id = ctx.newId();
    await ctx.db.insert("crm_notes", {
      id,
      tenantId: args.tenantId,
      text,
      contactId,
      dealId: args.dealId ?? null,
      authorId: await crmCaller(ctx),
      createdAt: ctx.now(),
    });
    return { id };
  },
});

// A task, optionally about a contact or a deal, due at `dueAt` (a time in ms, within ten years of now).
// If no sweep is due by then, the same transaction schedules `crmTaskSweep`, the internal mutation
// that marks tasks overdue: the task and the job commit together or not at all.
mutation("crmTaskCreate", {
  args: {
    tenantId: v.string(),
    title: v.string(),
    dueAt: v.number(),
    contactId: v.optional(v.string()),
    dealId: v.optional(v.string()),
  },
  access: "member",
  handler: async (ctx, args) => {
    await crmRequireMember(ctx, args.tenantId);
    const now = ctx.now();
    if (!(Math.abs(args.dueAt - now) <= CRM_MAX_DUE_MS)) throw new Error("dueAt must be a time in milliseconds, within ten years of now");
    let contactId = args.contactId ?? null;
    if (args.dealId !== undefined) {
      const deal = await crmGet(ctx, "crm_deals", args.dealId, args.tenantId, "deal");
      if (contactId !== null && contactId !== deal.contactId) throw new Error("the deal belongs to another contact");
      contactId = deal.contactId;
    } else if (contactId !== null) {
      await crmGet(ctx, "crm_contacts", contactId, args.tenantId, "contact");
    }
    const id = ctx.newId();
    await ctx.db.insert("crm_tasks", {
      id,
      tenantId: args.tenantId,
      title: crmText(args.title, "title", CRM_MAX_NAME),
      status: "open",
      dueAt: args.dueAt,
      contactId,
      dealId: args.dealId ?? null,
      ownerId: await crmCaller(ctx),
      createdAt: now,
      doneAt: null,
    });
    await crmSweepBy(ctx, args.tenantId, args.dueAt);
    return { id };
  },
});

mutation("crmTaskComplete", {
  args: { tenantId: v.string(), taskId: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await crmRequireMember(ctx, args.tenantId);
    const task = await crmGet(ctx, "crm_tasks", args.taskId, args.tenantId, "task");
    if (task.status === "done") return { done: false };
    // The sweep only marks tasks still "open", so it leaves this one alone.
    await ctx.db.patch("crm_tasks", args.taskId, { status: "done", doneAt: ctx.now() }, { tenantId: args.tenantId });
    return { done: true };
  },
});

// ---- writes: admins only ------------------------------------------------------------------------

// Reassigning checks that the new owner is a member of the team, so the field never names a stranger.
mutation("crmContactReassign", {
  args: { tenantId: v.string(), contactId: v.string(), ownerId: v.string() },
  access: { role: ["admin"] },
  handler: async (ctx, args) => {
    await crmRequireAdmin(ctx, args.tenantId);
    await crmGet(ctx, "crm_contacts", args.contactId, args.tenantId, "contact");
    await crmCheckOwner(ctx, args.tenantId, args.ownerId);
    await ctx.db.patch("crm_contacts", args.contactId, { ownerId: args.ownerId }, { tenantId: args.tenantId });
    return null;
  },
});

mutation("crmDealReassign", {
  args: { tenantId: v.string(), dealId: v.string(), ownerId: v.string() },
  access: { role: ["admin"] },
  handler: async (ctx, args) => {
    await crmRequireAdmin(ctx, args.tenantId);
    await crmGet(ctx, "crm_deals", args.dealId, args.tenantId, "deal");
    await crmCheckOwner(ctx, args.tenantId, args.ownerId);
    await ctx.db.patch("crm_deals", args.dealId, { ownerId: args.ownerId }, { tenantId: args.tenantId });
    return null;
  },
});

// Refuses while contacts still belong to the company: move or delete them first.
mutation("crmCompanyDelete", {
  args: { tenantId: v.string(), companyId: v.string() },
  access: { role: ["admin"] },
  handler: async (ctx, args) => {
    await crmRequireAdmin(ctx, args.tenantId);
    await crmGet(ctx, "crm_companies", args.companyId, args.tenantId, "company");
    const contact = await ctx.db
      .query("crm_contacts")
      .withIndex("by_tenant_company", (q) => q.eq("tenantId", args.tenantId).eq("companyId", args.companyId))
      .first();
    if (contact !== null) throw new Error("the company still has contacts");
    await ctx.db.delete("crm_companies", args.companyId, { tenantId: args.tenantId });
    return null;
  },
});

// Refuses while deals belong to the contact. Its notes and tasks are deleted in batches by crmPurge.
mutation("crmContactDelete", {
  args: { tenantId: v.string(), contactId: v.string() },
  access: { role: ["admin"] },
  handler: async (ctx, args) => {
    await crmRequireAdmin(ctx, args.tenantId);
    await crmGet(ctx, "crm_contacts", args.contactId, args.tenantId, "contact");
    const deal = await ctx.db
      .query("crm_deals")
      .withIndex("by_tenant_contact", (q) => q.eq("tenantId", args.tenantId).eq("contactId", args.contactId))
      .first();
    if (deal !== null) throw new Error("the contact still has deals");
    await ctx.db.delete("crm_contacts", args.contactId, { tenantId: args.tenantId });
    await ctx.scheduler.runAt(ctx.now(), "crmPurge", { tenantId: args.tenantId, kind: "contact", id: args.contactId });
    return null;
  },
});

// Deletes the deal now; its notes and tasks are deleted in batches by crmPurge.
mutation("crmDealDelete", {
  args: { tenantId: v.string(), dealId: v.string() },
  access: { role: ["admin"] },
  handler: async (ctx, args) => {
    await crmRequireAdmin(ctx, args.tenantId);
    await crmGet(ctx, "crm_deals", args.dealId, args.tenantId, "deal");
    await ctx.db.delete("crm_deals", args.dealId, { tenantId: args.tenantId });
    await ctx.scheduler.runAt(ctx.now(), "crmPurge", { tenantId: args.tenantId, kind: "deal", id: args.dealId });
    return null;
  },
});

// ---- jobs (no client can call these) ------------------------------------------------------------

// Runs at the time `crm_sweeps.nextAt` holds: marks the team's open tasks that are due as overdue,
// then schedules itself for the next open task's due time, or a day from now if that is later. A job whose `at` is not `nextAt` was
// replaced by an earlier one and does nothing. The tasks it reads are the `eq("status", "open")`
// range of `by_tenant_status_due` up to now, never the whole table.
internalMutation("crmTaskSweep", {
  args: { tenantId: v.string(), at: v.number() },
  handler: async (ctx, args) => {
    const state = await crmSweepState(ctx, args.tenantId);
    if (state === null || state.nextAt !== args.at) return { marked: 0 };
    const now = ctx.now();
    const due = await ctx.db
      .query("crm_tasks")
      .withIndex("by_tenant_status_due", (q) => q.eq("tenantId", args.tenantId).eq("status", "open").lte("dueAt", now))
      .take(CRM_SWEEP_BATCH)
      .list();
    for (const task of due) await ctx.db.patch("crm_tasks", task.id, { status: "overdue" }, { tenantId: args.tenantId });
    let next = null;
    if (due.length === CRM_SWEEP_BATCH) {
      next = now; // a full batch: there may be more due now
    } else {
      const upcoming = await ctx.db
        .query("crm_tasks")
        .withIndex("by_tenant_status_due", (q) => q.eq("tenantId", args.tenantId).eq("status", "open"))
        .take(1)
        .list();
      if (upcoming.length > 0) next = Math.min(Math.max(upcoming[0].dueAt, now), now + CRM_SWEEP_HORIZON_MS);
    }
    await ctx.db.patch("crm_sweeps", state.id, { nextAt: next }, { tenantId: args.tenantId });
    if (next !== null) await ctx.scheduler.runAt(next, "crmTaskSweep", { tenantId: args.tenantId, at: next });
    return { marked: due.length };
  },
});

// Deletes the notes and tasks of a deleted contact or deal, CRM_PURGE_BATCH rows of each table per run,
// and schedules itself again while a batch came back full.
internalMutation("crmPurge", {
  args: { tenantId: v.string(), kind: v.string(), id: v.string() },
  handler: async (ctx, args) => {
    const field = args.kind === "deal" ? "dealId" : "contactId";
    const indexName = args.kind === "deal" ? "by_tenant_deal" : "by_tenant_contact";
    let more = false;
    for (const table of ["crm_notes", "crm_tasks"]) {
      const rows = await ctx.db
        .query(table)
        .withIndex(indexName, (q) => q.eq("tenantId", args.tenantId).eq(field, args.id))
        .take(CRM_PURGE_BATCH)
        .list();
      for (const row of rows) await ctx.db.delete(table, row.id, { tenantId: args.tenantId });
      if (rows.length === CRM_PURGE_BATCH) more = true;
    }
    if (more) await ctx.scheduler.runAt(ctx.now(), "crmPurge", args);
    return { more };
  },
});
