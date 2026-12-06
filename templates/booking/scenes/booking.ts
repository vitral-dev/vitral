// Booking template: services, weekly opening hours and appointments for a team (`tenantId` = the
// business). Copy this file next to `members.ts` in the scenes folder of a scenes repo (see README.md).
//
// - Staff functions take `access: "member"`, or `{ role: ["admin"] }` for services and opening hours,
//   and repeat that guard in the handler with `ctx.auth.requireMember`.
// - The three `resCustomer*` functions are for the business's own backend, which books on behalf of an
//   end customer: `access: "server"`, so only a server key (the project key, or a key scoped to the
//   team) passes, never a browser user. They return no other customer's data. See "Customers" in the
//   README before you change that.
// - Every read is an index range or an equality `where` that starts with `tenantId`; every index starts
//   with `tenantId`; every read of one row by id passes `{ tenantId }`.
// - No `Date` and no `Math.random`: times come from `ctx.now()`, ids from `ctx.newId()`. Times are UTC
//   milliseconds. Opening hours are minutes from local midnight, and the team has one fixed UTC offset in
//   minutes (`utcOffsetMin`); a daylight-saving change is the owner's to apply by setting the new offset.
// - One calendar per team: one appointment at a time. A business with several chairs or rooms makes one
//   team per chair or room.
// - Every name this file declares at file level has the `res` / `RES_` prefix: all scenes of a
//   deployment share one namespace.

const RES_ADMIN_ROLES = ["admin"];
const RES_STATUSES = ["booked", "reminded", "done", "cancelled"];
const RES_DEFAULT_LIMIT = 100;
const RES_MAX_LIMIT = 200;
const RES_MAX_NAME = 200;
const RES_MS_PER_MIN = 60_000;
const RES_DAY_MS = 86_400_000;
// A service lasts at most 8 hours and its buffer at most 2 hours, so no appointment blocks the calendar
// for longer than RES_MAX_BLOCK_MS. The double-booking check relies on that bound (see `resBusy`).
const RES_MAX_DURATION_MIN = 480;
const RES_MAX_BUFFER_MIN = 120;
const RES_MAX_BLOCK_MS = (RES_MAX_DURATION_MIN + RES_MAX_BUFFER_MIN) * RES_MS_PER_MIN;
// An appointment starts at most a year (366 days) from now.
const RES_MAX_AHEAD_MS = 366 * RES_DAY_MS;
// A local day number (days since 1970-01-01) a query accepts: up to about the year 2189.
const RES_MAX_DAY = 80_000;
const RES_MAX_INTERVALS_PER_DAY = 6;
// The most appointments the check for a free time reads. A window with more than this fails closed (the
// booking is refused) instead of looking at part of it.
const RES_WINDOW_CAP = 500;
// Appointments one `resReminderSweep` run marks before it schedules itself again.
const RES_SWEEP_BATCH = 100;
// A sweep is never scheduled further ahead than this, so a job left in the queue runs (and leaves it)
// within a day, however far away the next reminder is.
const RES_SWEEP_HORIZON_MS = 86_400_000;
// A sweep that is this late is taken as lost (see `resSweepBy`).
const RES_SWEEP_LOST_MS = 15 * 60_000;

const resNullableString = v.union(v.string(), v.null());
const resNullableNumber = v.union(v.number(), v.null());

// One row per team. `hours` has seven lists, Monday first (index 0) to Sunday (index 6); each list holds
// the day's opening intervals as minutes from local midnight, `0 <= openMin < closeMin <= 1440`.
defineTable("res_settings", {
  utcOffsetMin: v.number(),
  remindBeforeMin: v.number(),
  slotStepMin: v.number(),
  hours: v.array(v.array(v.object({ openMin: v.number(), closeMin: v.number() }))),
  updatedAt: v.number(),
});
defineTable("res_services", {
  name: v.string(),
  durationMin: v.number(),
  bufferMin: v.number(),
  active: v.boolean(),
  createdAt: v.number(),
});
// `startAt` .. `endAt` is the service; `endAt` .. `blockedUntil` is its buffer. The calendar is busy from
// `startAt` to `blockedUntil`. `status`: "booked" -> "reminded" (by resReminderSweep, when `remindAt`
// has passed) -> "done"; "booked" or "reminded" -> "cancelled" or "done" (by staff).
defineTable("res_appointments", {
  serviceId: v.string(),
  serviceName: v.string(),
  customerName: v.string(),
  customerContact: v.string(),
  startAt: v.number(),
  endAt: v.number(),
  blockedUntil: v.number(),
  remindAt: v.number(),
  status: v.string(),
  // "staff" (resBook) or "customer" (resCustomerBook).
  source: v.string(),
  createdBy: resNullableString,
  createdAt: v.number(),
  remindedAt: resNullableNumber,
  closedAt: resNullableNumber,
});
// One row per team: the run time of the team's pending sweep job (`resReminderSweep`), or null.
defineTable("res_sweeps", { nextAt: resNullableNumber });

index("res_settings", "by_tenant", ["tenantId"]);
index("res_services", "by_tenant_name", ["tenantId", "name"]);
index("res_services", "by_tenant_active_name", ["tenantId", "active", "name"]);
// The calendar: a day, and the window the double-booking check reads.
index("res_appointments", "by_tenant_start", ["tenantId", "startAt"]);
// The "to remind" screen (status "reminded") by start time.
index("res_appointments", "by_tenant_status_start", ["tenantId", "status", "startAt"]);
// What the sweep reads: the "booked" appointments by reminder time.
index("res_appointments", "by_tenant_status_remind", ["tenantId", "status", "remindAt"]);
index("res_sweeps", "by_tenant", ["tenantId"]);

// ---- helpers ------------------------------------------------------------------------------------

async function resRequireMember(ctx, tenantId) {
  await ctx.auth.requireMember(tenantId);
}

// `{ role }` does not let a key scoped to a tenant through; the project key and a user with the
// `admin` token do.
async function resRequireAdmin(ctx, tenantId) {
  await ctx.auth.requireMember(tenantId, { role: RES_ADMIN_ROLES });
}

// For `access: "server"`: the engine's gate already lets through only the project key and a key scoped
// to `tenantId`; this repeats it, as `requireMember` is repeated under "member".
function resRequireServer(ctx, tenantId) {
  const key = ctx.auth.serverKey();
  if (key === null || (key.tenantId !== null && key.tenantId !== tenantId)) throw new Error("no access to this tenant");
}

// The caller's tokenIdentifier, or null for a server key.
async function resCaller(ctx) {
  const me = await ctx.auth.getUserIdentity();
  return me === null ? null : me.tokenIdentifier;
}

function resLimit(limit) {
  if (limit === undefined) return RES_DEFAULT_LIMIT;
  return Math.min(RES_MAX_LIMIT, Math.max(1, Math.floor(limit)));
}

function resText(value, label, max) {
  if (typeof value !== "string") throw new Error(`${label} must be text`);
  const text = value.trim();
  if (text === "") throw new Error(`${label} is required`);
  if (text.length > max) throw new Error(`${label} is longer than ${max} characters`);
  return text;
}

// A whole number in [min, max]; NaN, infinities and fractions fail.
function resInt(value, label, min, max) {
  if (!Number.isInteger(value) || value < min || value > max) throw new Error(`${label} must be a whole number from ${min} to ${max}`);
  return value;
}

function resDayArg(day) {
  return resInt(day, "day", 0, RES_MAX_DAY);
}

// One row by id, in this tenant: another tenant's row reads as missing.
async function resGet(ctx, table, id, tenantId, label) {
  const row = await ctx.db.get(table, id, { tenantId });
  if (row === null) throw new Error(`${label} not found`);
  return row;
}

async function resSettingsRow(ctx, tenantId) {
  return await ctx.db.query("res_settings").withIndex("by_tenant", (q) => q.eq("tenantId", tenantId)).first();
}

// ---- time ---------------------------------------------------------------------------------------
//
// A "day" is a local calendar day, counted in days since 1970-01-01 (day 0 is Thursday 1970-01-01). The
// team's local time is UTC plus `utcOffsetMin`. Nothing here knows about daylight saving time.

function resDayOf(startAt, utcOffsetMin) {
  return Math.floor((startAt + utcOffsetMin * RES_MS_PER_MIN) / RES_DAY_MS);
}

// UTC milliseconds of local midnight at the start of `day`.
function resDayStart(day, utcOffsetMin) {
  return day * RES_DAY_MS - utcOffsetMin * RES_MS_PER_MIN;
}

// 0 = Monday ... 6 = Sunday.
function resWeekday(day) {
  return (((day % 7) + 7) + 3) % 7;
}

// Every time (UTC ms) a `service` can start on `day`: multiples of the team's step inside an opening
// interval, with the whole service (not its buffer) ending by the interval's close.
function resSlotStarts(settings, service, day) {
  const base = resDayStart(day, settings.utcOffsetMin);
  const step = settings.slotStepMin;
  const out = [];
  for (const interval of settings.hours[resWeekday(day)]) {
    for (let m = Math.ceil(interval.openMin / step) * step; m + service.durationMin <= interval.closeMin; m += step) {
      out.push(base + m * RES_MS_PER_MIN);
    }
  }
  return out;
}

// The non-cancelled appointments that can overlap anything that starts in (from, to): those that start
// inside it. An appointment that starts at or before `from` is over by `from + RES_MAX_BLOCK_MS`, so
// callers pass `from = start - RES_MAX_BLOCK_MS`. This is an index range read, and the engine checks
// every range a mutation read against the commits that landed meanwhile (see "No double booking" in the
// README).
async function resBusy(ctx, tenantId, from, to) {
  const rows = await ctx.db
    .query("res_appointments")
    .withIndex("by_tenant_start", (q) => q.eq("tenantId", tenantId).gt("startAt", from).lt("startAt", to))
    .take(RES_WINDOW_CAP + 1)
    .list();
  if (rows.length > RES_WINDOW_CAP) throw new Error("too many appointments around that time to check it");
  return rows.filter((a) => a.status !== "cancelled");
}

function resOverlaps(busy, startAt, blockedUntil) {
  return busy.some((a) => a.startAt < blockedUntil && a.blockedUntil > startAt);
}

// The free start times of `service` on `day`, from `after` on if given (a query has no clock: the caller
// passes its own; `resBook` checks the real one).
async function resFreeSlots(ctx, tenantId, serviceId, day, after) {
  resDayArg(day);
  if (after !== undefined && !(Number.isFinite(after) && Math.abs(after) <= 8.64e15)) throw new Error("after must be a time in milliseconds");
  const service = await resGet(ctx, "res_services", serviceId, tenantId, "service");
  const settings = await resSettingsRow(ctx, tenantId);
  if (!service.active || settings === null) return { day, durationMin: service.durationMin, slots: [] };
  const start = resDayStart(day, settings.utcOffsetMin);
  // A slot late in the day blocks the calendar past local midnight (its buffer need not end by closing
  // time), so the window reaches `RES_MAX_BLOCK_MS` into the next day, as `resBook` reads it.
  const busy = await resBusy(ctx, tenantId, start - RES_MAX_BLOCK_MS, start + RES_DAY_MS + RES_MAX_BLOCK_MS);
  const blockMs = (service.durationMin + service.bufferMin) * RES_MS_PER_MIN;
  const slots = resSlotStarts(settings, service, day).filter((s) => (after === undefined || s >= after) && !resOverlaps(busy, s, s + blockMs));
  return { day, durationMin: service.durationMin, slots };
}

// ---- the sweep: one pending job per team, not one per appointment -------------------------------
//
// Every job in the queue, pending or running, counts against the team's `jobsQueued` limit (10 000 by
// default), even a job due in a year; past it, scheduling fails with `QueueFull` and the whole
// mutation is rolled back. A job per appointment would let a busy team stop booking. So `res_sweeps`
// records when the team's next sweep is due, and an appointment only schedules a job when its reminder
// falls due before that.
// A job cannot be cancelled: the one a new, earlier reminder makes stays in the queue and finds nothing
// to do when its time comes. To keep those leftovers few, a sweep is never scheduled more than
// RES_SWEEP_HORIZON_MS (one day) ahead, so every leftover job runs out within a day.
// A job that fails for good (the engine gives up after four attempts, for example when the function
// was missing during a deploy) would leave `nextAt` in the past and stop every later sweep. So a
// `nextAt` more than RES_SWEEP_LOST_MS in the past is taken as lost and replaced; the lost job, if it
// ever runs, sees `nextAt !== args.at` and does nothing.

async function resSweepState(ctx, tenantId) {
  return await ctx.db.query("res_sweeps").withIndex("by_tenant", (q) => q.eq("tenantId", tenantId)).first();
}

// Records that a sweep runs at `at` (at most a day from now, never in the past) and schedules it, unless
// one is already due at that time or earlier.
async function resSweepBy(ctx, tenantId, at) {
  const state = await resSweepState(ctx, tenantId);
  const now = ctx.now();
  const when = Math.max(now, Math.min(at, now + RES_SWEEP_HORIZON_MS));
  const pending = state !== null && state.nextAt !== null && state.nextAt >= now - RES_SWEEP_LOST_MS;
  if (pending && state.nextAt <= when) return;
  if (state === null) await ctx.db.insert("res_sweeps", { id: ctx.newId(), tenantId, nextAt: when });
  else await ctx.db.patch("res_sweeps", state.id, { nextAt: when }, { tenantId });
  // A scheduled mutation ignores `idempotencyKey` (only actions keep it): the job is safe to run twice
  // because it only acts on `res_sweeps.nextAt` and on appointments still "booked".
  await ctx.scheduler.runAt(when, "resReminderSweep", { tenantId, at: when });
}

// ---- booking ------------------------------------------------------------------------------------

// Checks everything, then inserts. The read of the calendar (`resBusy`) and the insert are in one
// mutation, so they are one transaction: if another booking commits a row in the window this one read,
// the engine rejects this commit as a conflict and runs the handler again, which then sees that row and
// refuses with "that time is not available".
async function resBookCore(ctx, args, source, createdBy) {
  const tenantId = args.tenantId;
  const now = ctx.now();
  const startAt = args.startAt;
  if (!Number.isInteger(startAt) || startAt < now || startAt > now + RES_MAX_AHEAD_MS) {
    throw new Error("startAt must be a time in milliseconds, from now to a year ahead");
  }
  const customerName = resText(args.customerName, "customerName", RES_MAX_NAME);
  const customerContact = resText(args.customerContact, "customerContact", RES_MAX_NAME);
  const settings = await resSettingsRow(ctx, tenantId);
  if (settings === null) throw new Error("the opening hours are not set");
  const service = await resGet(ctx, "res_services", args.serviceId, tenantId, "service");
  if (!service.active) throw new Error("service not found");
  if (!resSlotStarts(settings, service, resDayOf(startAt, settings.utcOffsetMin)).includes(startAt)) {
    throw new Error("that time is not an opening slot for this service");
  }
  const endAt = startAt + service.durationMin * RES_MS_PER_MIN;
  const blockedUntil = endAt + service.bufferMin * RES_MS_PER_MIN;
  const busy = await resBusy(ctx, tenantId, startAt - RES_MAX_BLOCK_MS, blockedUntil);
  if (resOverlaps(busy, startAt, blockedUntil)) throw new Error("that time is not available");
  const remindAt = startAt - settings.remindBeforeMin * RES_MS_PER_MIN;
  const id = ctx.newId();
  await ctx.db.insert("res_appointments", {
    id,
    tenantId,
    serviceId: service.id,
    serviceName: service.name,
    customerName,
    customerContact,
    startAt,
    endAt,
    blockedUntil,
    remindAt,
    status: "booked",
    source,
    createdBy,
    createdAt: now,
    remindedAt: null,
    closedAt: null,
  });
  await resSweepBy(ctx, tenantId, remindAt);
  return { id, startAt, endAt };
}

// ---- reads for staff (what a calendar screen subscribes to) -------------------------------------

query("resSettingsGet", {
  args: { tenantId: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await resRequireMember(ctx, args.tenantId);
    return await resSettingsRow(ctx, args.tenantId);
  },
});

query("resServicesList", {
  args: { tenantId: v.string(), limit: v.optional(v.number()) },
  access: "member",
  handler: async (ctx, args) => {
    await resRequireMember(ctx, args.tenantId);
    return await ctx.db
      .query("res_services")
      .withIndex("by_tenant_name", (q) => q.eq("tenantId", args.tenantId))
      .take(resLimit(args.limit))
      .list();
  },
});

// The free start times of a service on a local day. `after` is optional: a time in ms from the caller's
// clock, to leave out the slots that have already gone by.
query("resSlots", {
  args: { tenantId: v.string(), serviceId: v.string(), day: v.number(), after: v.optional(v.number()) },
  access: "member",
  handler: async (ctx, args) => {
    await resRequireMember(ctx, args.tenantId);
    return await resFreeSlots(ctx, args.tenantId, args.serviceId, args.day, args.after);
  },
});

// One local day of the calendar, by start time, every status (a screen can hide the cancelled ones).
query("resDay", {
  args: { tenantId: v.string(), day: v.number(), limit: v.optional(v.number()) },
  access: "member",
  handler: async (ctx, args) => {
    await resRequireMember(ctx, args.tenantId);
    resDayArg(args.day);
    const settings = await resSettingsRow(ctx, args.tenantId);
    if (settings === null) return [];
    const start = resDayStart(args.day, settings.utcOffsetMin);
    return await ctx.db
      .query("res_appointments")
      .withIndex("by_tenant_start", (q) => q.eq("tenantId", args.tenantId).gte("startAt", start).lt("startAt", start + RES_DAY_MS))
      .take(resLimit(args.limit))
      .list();
  },
});

// The screen of appointments to remind: those `resReminderSweep` marked "reminded", by start time.
// Whoever contacts the customer does it outside this template; `resComplete` or `resCancel` takes the
// appointment off the list.
query("resToRemind", {
  args: { tenantId: v.string(), limit: v.optional(v.number()) },
  access: "member",
  handler: async (ctx, args) => {
    await resRequireMember(ctx, args.tenantId);
    return await ctx.db
      .query("res_appointments")
      .withIndex("by_tenant_status_start", (q) => q.eq("tenantId", args.tenantId).eq("status", "reminded"))
      .take(resLimit(args.limit))
      .list();
  },
});

query("resAppointmentGet", {
  args: { tenantId: v.string(), appointmentId: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await resRequireMember(ctx, args.tenantId);
    return await ctx.db.get("res_appointments", args.appointmentId, { tenantId: args.tenantId });
  },
});

// ---- writes: any member -------------------------------------------------------------------------

// Books `serviceId` at `startAt`, which must be one of the times `resSlots` lists and not in the past.
mutation("resBook", {
  args: {
    tenantId: v.string(),
    serviceId: v.string(),
    startAt: v.number(),
    customerName: v.string(),
    customerContact: v.string(),
  },
  access: "member",
  handler: async (ctx, args) => {
    await resRequireMember(ctx, args.tenantId);
    return await resBookCore(ctx, args, "staff", await resCaller(ctx));
  },
});

// "booked" or "reminded" -> "cancelled", which frees the time. Cancelling twice is a no-op.
mutation("resCancel", {
  args: { tenantId: v.string(), appointmentId: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await resRequireMember(ctx, args.tenantId);
    const row = await resGet(ctx, "res_appointments", args.appointmentId, args.tenantId, "appointment");
    if (row.status === "cancelled") return { changed: false };
    if (row.status === "done") throw new Error("a finished appointment cannot be cancelled");
    await ctx.db.patch("res_appointments", row.id, { status: "cancelled", closedAt: ctx.now() }, { tenantId: args.tenantId });
    return { changed: true };
  },
});

// "booked" or "reminded" -> "done". The sweep only marks appointments still "booked", so it leaves it alone.
mutation("resComplete", {
  args: { tenantId: v.string(), appointmentId: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await resRequireMember(ctx, args.tenantId);
    const row = await resGet(ctx, "res_appointments", args.appointmentId, args.tenantId, "appointment");
    if (row.status === "done") return { changed: false };
    if (row.status === "cancelled") throw new Error("a cancelled appointment cannot be completed");
    await ctx.db.patch("res_appointments", row.id, { status: "done", closedAt: ctx.now() }, { tenantId: args.tenantId });
    return { changed: true };
  },
});

// ---- writes: admins only ------------------------------------------------------------------------

mutation("resServiceCreate", {
  args: { tenantId: v.string(), name: v.string(), durationMin: v.number(), bufferMin: v.optional(v.number()) },
  access: { role: ["admin"] },
  handler: async (ctx, args) => {
    await resRequireAdmin(ctx, args.tenantId);
    const id = ctx.newId();
    await ctx.db.insert("res_services", {
      id,
      tenantId: args.tenantId,
      name: resText(args.name, "name", RES_MAX_NAME),
      durationMin: resInt(args.durationMin, "durationMin", 5, RES_MAX_DURATION_MIN),
      bufferMin: resInt(args.bufferMin ?? 0, "bufferMin", 0, RES_MAX_BUFFER_MIN),
      active: true,
      createdAt: ctx.now(),
    });
    return { id };
  },
});

// Changes a service. Appointments already booked keep the times they were booked with. A service is
// never deleted: `active: false` hides it from new bookings and from `resCustomerServices`.
mutation("resServiceUpdate", {
  args: {
    tenantId: v.string(),
    serviceId: v.string(),
    name: v.optional(v.string()),
    durationMin: v.optional(v.number()),
    bufferMin: v.optional(v.number()),
    active: v.optional(v.boolean()),
  },
  access: { role: ["admin"] },
  handler: async (ctx, args) => {
    await resRequireAdmin(ctx, args.tenantId);
    await resGet(ctx, "res_services", args.serviceId, args.tenantId, "service");
    const fields = {};
    if (args.name !== undefined) fields.name = resText(args.name, "name", RES_MAX_NAME);
    if (args.durationMin !== undefined) fields.durationMin = resInt(args.durationMin, "durationMin", 5, RES_MAX_DURATION_MIN);
    if (args.bufferMin !== undefined) fields.bufferMin = resInt(args.bufferMin, "bufferMin", 0, RES_MAX_BUFFER_MIN);
    if (args.active !== undefined) fields.active = args.active;
    await ctx.db.patch("res_services", args.serviceId, fields, { tenantId: args.tenantId });
    return null;
  },
});

// Sets the team's opening hours and clock settings, all at once (one row per team):
//   - `utcOffsetMin`: local time minus UTC, in minutes (-720 to 840). Fixed: change it when daylight
//     saving time changes. Times already booked do not move.
//   - `slotStepMin`: the grid appointments start on, in minutes from local midnight (5 to 240).
//   - `remindBeforeMin`: an appointment is marked "reminded" this many minutes before it starts (0 to
//     10080). It applies to appointments booked from now on.
//   - `hours`: seven lists, Monday first; each is the day's opening intervals `{ openMin, closeMin }` in
//     minutes from local midnight (0 to 1440), in order and not overlapping, at most six per day. An
//     interval does not cross midnight. An empty list is a closed day.
mutation("resSettingsSet", {
  args: {
    tenantId: v.string(),
    utcOffsetMin: v.number(),
    slotStepMin: v.number(),
    remindBeforeMin: v.number(),
    hours: v.array(v.array(v.object({ openMin: v.number(), closeMin: v.number() }))),
  },
  access: { role: ["admin"] },
  handler: async (ctx, args) => {
    await resRequireAdmin(ctx, args.tenantId);
    const fields = {
      utcOffsetMin: resInt(args.utcOffsetMin, "utcOffsetMin", -720, 840),
      slotStepMin: resInt(args.slotStepMin, "slotStepMin", 5, 240),
      remindBeforeMin: resInt(args.remindBeforeMin, "remindBeforeMin", 0, 7 * 24 * 60),
      hours: resCheckHours(args.hours),
      updatedAt: ctx.now(),
    };
    const row = await resSettingsRow(ctx, args.tenantId);
    if (row === null) await ctx.db.insert("res_settings", { id: ctx.newId(), tenantId: args.tenantId, ...fields });
    else await ctx.db.patch("res_settings", row.id, fields, { tenantId: args.tenantId });
    return null;
  },
});

function resCheckHours(hours) {
  if (!Array.isArray(hours) || hours.length !== 7) throw new Error("hours must have seven days, Monday first");
  return hours.map((day, i) => {
    if (!Array.isArray(day) || day.length > RES_MAX_INTERVALS_PER_DAY) throw new Error(`day ${i}: at most ${RES_MAX_INTERVALS_PER_DAY} opening intervals`);
    let previousClose = 0;
    return day.map((interval) => {
      const openMin = resInt(interval.openMin, `day ${i}: openMin`, 0, 1439);
      const closeMin = resInt(interval.closeMin, `day ${i}: closeMin`, 1, 1440);
      if (openMin >= closeMin) throw new Error(`day ${i}: an interval must open before it closes`);
      if (openMin < previousClose) throw new Error(`day ${i}: intervals must be in order and not overlap`);
      previousClose = closeMin;
      return { openMin, closeMin };
    });
  });
}

// ---- for the business's own backend: server key only --------------------------------------------
//
// A browser user cannot call these (no `member`, no JWT), and they return nothing about other customers.
// The backend that holds the key must do its own rate limiting and verification: see the README.

query("resCustomerServices", {
  args: { tenantId: v.string() },
  access: "server",
  handler: async (ctx, args) => {
    resRequireServer(ctx, args.tenantId);
    const rows = await ctx.db
      .query("res_services")
      .withIndex("by_tenant_active_name", (q) => q.eq("tenantId", args.tenantId).eq("active", true))
      .take(RES_MAX_LIMIT)
      .list();
    return rows.map((s) => ({ id: s.id, name: s.name, durationMin: s.durationMin }));
  },
});

query("resCustomerSlots", {
  args: { tenantId: v.string(), serviceId: v.string(), day: v.number(), after: v.optional(v.number()) },
  access: "server",
  handler: async (ctx, args) => {
    resRequireServer(ctx, args.tenantId);
    return await resFreeSlots(ctx, args.tenantId, args.serviceId, args.day, args.after);
  },
});

// Books for a customer. Returns only the id and the times.
mutation("resCustomerBook", {
  args: {
    tenantId: v.string(),
    serviceId: v.string(),
    startAt: v.number(),
    customerName: v.string(),
    customerContact: v.string(),
  },
  access: "server",
  handler: async (ctx, args) => {
    resRequireServer(ctx, args.tenantId);
    return await resBookCore(ctx, args, "customer", null);
  },
});

// ---- jobs (no client can call these) ------------------------------------------------------------

// Runs at the time `res_sweeps.nextAt` holds: marks the team's "booked" appointments whose reminder time
// has passed as "reminded", then schedules itself for the next one's reminder time, or a day from now if
// that is later. A job whose `at` is not `nextAt` was replaced by an earlier one and does nothing. The
// appointments it reads are the `eq("status", "booked")` range of `by_tenant_status_remind` up to now,
// never the whole table.
internalMutation("resReminderSweep", {
  args: { tenantId: v.string(), at: v.number() },
  handler: async (ctx, args) => {
    const state = await resSweepState(ctx, args.tenantId);
    if (state === null || state.nextAt !== args.at) return { marked: 0 };
    const now = ctx.now();
    const due = await ctx.db
      .query("res_appointments")
      .withIndex("by_tenant_status_remind", (q) => q.eq("tenantId", args.tenantId).eq("status", "booked").lte("remindAt", now))
      .take(RES_SWEEP_BATCH)
      .list();
    for (const row of due) {
      await ctx.db.patch("res_appointments", row.id, { status: "reminded", remindedAt: now }, { tenantId: args.tenantId });
    }
    let next = null;
    if (due.length === RES_SWEEP_BATCH) {
      next = now; // a full batch: there may be more due now
    } else {
      const upcoming = await ctx.db
        .query("res_appointments")
        .withIndex("by_tenant_status_remind", (q) => q.eq("tenantId", args.tenantId).eq("status", "booked"))
        .take(1)
        .list();
      if (upcoming.length > 0) next = Math.min(Math.max(upcoming[0].remindAt, now), now + RES_SWEEP_HORIZON_MS);
    }
    await ctx.db.patch("res_sweeps", state.id, { nextAt: next }, { tenantId: args.tenantId });
    if (next !== null) await ctx.scheduler.runAt(next, "resReminderSweep", { tenantId: args.tenantId, at: next });
    return { marked: due.length };
  },
});
