# Booking template

A tested example of a multi-tenant appointment backend on [Vitral](https://github.com/vitral-dev/vitral):
services with a duration and a buffer, weekly opening hours, appointments that cannot overlap, and a
list of appointments that are due a reminder. The tenant is the business (`tenantId`). It is meant to
be copied and adapted, not installed.

## What it covers

| Piece | How |
|---|---|
| Tenant | `tenantId` is the business. Every read is an index range or an equality `where` that starts with `tenantId`, every index starts with `tenantId`, and every read and patch of a row by id passes `{ tenantId }`, so another business's row reads as "not found". |
| Model | **One calendar per team, with the opening hours of the team**, not per resource. It is the simpler model that is still correct: one appointment at a time, so the overlap check is one index range. A business with several chairs or rooms makes one team per chair or room. A per-resource model needs a `resourceId` in every table, index and check, and a search over "any free resource". |
| Tables | `res_services`, `res_settings` (one row per team: opening hours, UTC offset, slot step, reminder lead time), `res_appointments`, and `res_sweeps` (one row per team for the reminder sweep), each with a `defineTable` schema and the indexes at the top of `scenes/booking.ts`. |
| Access | Staff: `access: "member"` and `await ctx.auth.requireMember(args.tenantId)`. Services and hours: `access: { role: ["admin"] }` and `requireMember(args.tenantId, { role: ["admin"] })` (a key scoped to a tenant does not pass; see [access](https://github.com/vitral-dev/vitral/blob/main/docs/operations/access.md)). End customers: `access: "server"`, see Customers below. |
| Clock and ids | Times come from `ctx.now()` and ids from `ctx.newId()` in mutations. There is no `Date` and no `Math.random`. |
| Times from clients | `startAt` must be a whole number of milliseconds from now to a year ahead and one of the slots below; `day` is a whole number from 0 to 80 000; `after` must be finite; hours, step, offset and reminder lead time are whole numbers in the ranges listed under `resSettingsSet` in the file. Anything else is refused and nothing is stored. |
| Names | Every function and file-level name starts with `res` / `RES_`: all the scenes of a deployment share one namespace. |

## Time zones

All times stored are UTC milliseconds. The team's **local time is UTC plus one fixed offset in
minutes** (`utcOffsetMin`, -720 to 840), and opening hours are minutes from local midnight, Monday
first. The scene runs in an isolate with no `Date` and no `Intl`, so it cannot look up a time zone
database. A "day" in the queries is a local calendar day counted in days since 1970-01-01 (the client
computes it; day 0 is Thursday 1970-01-01), and slot generation is a pure function of that day, the
team's settings and the booked appointments.

Daylight saving time is out of scope. When the clock of the business changes, an admin sets the new
`utcOffsetMin` with `resSettingsSet`. Appointments already booked keep their UTC time, so their local
time shifts by an hour; the template does not move them. An opening interval does not cross local
midnight (end it at 1440 and start the next day at 0).

## No double booking

The check and the insert are in one mutation, `resBook` (and `resCustomerBook`, which shares its code).
A mutation runs in a transaction with optimistic concurrency control, and the engine retries it on a
conflict ([architecture](https://github.com/vitral-dev/vitral/blob/main/docs/architecture.md)):

1. The handler reads the team's appointments whose `startAt` is in `(startAt − 10 hours, blockedUntil)`,
   where `blockedUntil` is the end of the new appointment's buffer (an index range on `by_tenant_start`,
   at most 500 rows), and refuses if one that is not cancelled overlaps `[startAt, blockedUntil)`.
2. It inserts the appointment.
3. At commit the engine takes the lock of that team, compares the ranges the handler read with the
   commits that landed since it started, and, if a commit changed a row inside a range it read, rejects
   this one as a conflict and runs the handler again from the start (up to 30 attempts, with a short
   random pause).
4. The second run reads the first booking and refuses with `that time is not available`.

The conflict check is per team, so two businesses never wait for each other. Two requests for
different times whose windows share a start time also conflict once and the loser succeeds on its retry.
The window reaches ten hours back because that is the longest an appointment can block. Every appointment blocks the calendar from its
start to the end of its buffer; a cancelled one blocks nothing, a done one still does. Because it
relies on that ten-hour bound, a service lasts at most 8 hours and its buffer at most 2 hours. A window
with more than 500 appointments (cancelled ones count) fails closed: the booking is refused.

The test `cli/test/template-booking.test.ts` fires ten requests for the same slot at once, eight for
overlapping slots, and three for separate slots, and checks that exactly one appointment exists in the
first two cases and that all three succeed in the last.

## Customers

An end customer is not a member of the team, so the staff functions are closed to them. The template
looks at what `docs/operations/access.md` offers and ships the narrowest real option:

- `resCustomerServices`, `resCustomerSlots` and `resCustomerBook` take `access: "server"`: only a server
  key passes, the project key or one scoped to the team (`vitral keys create NAME --tenant T`). A browser
  user, with or without a token, and a call without a credential are refused. They return only service
  names and durations, free times, and the id and times of the new appointment, never another
  customer's name or contact.
- The business's own backend (the server behind its booking page or form) holds that key, checks the
  customer (a captcha, a code sent to the contact they gave, whatever the business needs), applies its
  own rate limit, and calls the three functions. The browser never sees the key.

Read these limits before you rely on it:

- **A key scoped to a team passes every `"member"` function of that team**, not only the three above
  (`docs/operations/access.md`, modes table). A leaked key can read and cancel appointments. Keep one key per team,
  only on the server, and rotate it if it leaks. The engine has no way to restrict a key to chosen
  functions.
- **`{ public }` or `{ custom }` is not used on purpose.** A public function that takes `tenantId` lets
  any caller name any team, and the scenes-repo checks flag it (`wide-access` in the tenant review,
  `--allow` in the neighbor test). If you open it to browsers anyway, the handler is the only guard:
  it must check the team itself, and abuse protection moves to you.
- **Rate limits are per team, not per customer.** The engine's limits ([limits](https://github.com/vitral-dev/vitral/blob/main/docs/operations/limits.md))
  count queries and mutations per tenant, per process, and the tenant of a scoped key is its team. A
  flood of booking attempts through your backend uses the team's budget and can make the staff's own
  calls get `TooManyRequests`. The template adds no limit per customer, per contact or per day: an
  attacker who passes your backend's checks can fill the calendar with real slots. Cap that in the
  backend (per IP, per contact, per day) and, if you need it, in the scene (for example a limit of
  active appointments per `customerContact`).
- A customer cannot cancel or move an appointment through the template. That needs a secret the
  customer holds (a token stored on the appointment and returned by `resCustomerBook`) and a function
  that checks it; it is not included. Staff cancel with `resCancel`.

If you do not have a backend of your own, the safe use is staff-only: the business enters appointments
with `resBook` (staff are `member`) and the three `resCustomer*` functions stay unused.

## Reminders

An appointment has a `remindAt` time: `startAt` minus the team's `remindBeforeMin`, fixed when the
appointment is booked (a later change of `remindBeforeMin` applies to new appointments). When that time
passes, the internal mutation `resReminderSweep` changes its status from `booked` to `reminded`, and the
query `resToRemind` lists the `reminded` ones by start time: that is the "to remind" screen. Someone on
the staff contacts the customer however the business does it, outside this template, and then the
appointment is completed (`resComplete`) or cancelled (`resCancel`), which takes it off the list. An
appointment booked inside the reminder window (or booked for the same day) is marked within a moment.

Statuses: `booked`, then `reminded` (by the sweep), then `done` or `cancelled` (by staff; `booked`
and `reminded` can go straight to either). Nothing closes an appointment by itself after its time.

The sweep is one job per team, not one per appointment:

- `resBook` inserts the appointment and, in the same transaction, schedules `resReminderSweep` with
  `ctx.scheduler.runAt(...)` only if the team's next sweep (the row in `res_sweeps`) is later than this
  reminder, and never more than a day ahead. The sweep marks the `booked` appointments whose `remindAt`
  has passed (an index range on `by_tenant_status_remind`, up to 100 per run) and schedules itself for
  the next one, or a day from now if that is later.
- Every job in the queue, pending or running and even one due in a year, counts against the team's
  `jobsQueued` limit (10 000 by default). When it is full, scheduling fails with `QueueFull` and the
  whole mutation is rolled back, so a job per appointment would stop a busy team from booking. A job
  cannot be cancelled, so a reminder due before the pending sweep adds one more job, which finds nothing
  to do when it runs. Because a sweep is never scheduled more than a day ahead, every leftover job runs
  within a day.
- If a sweep job fails for good (the engine gives up after four attempts, for example when the function
  was missing during a deploy), the next booking sees that the recorded sweep time is more than 15
  minutes in the past, takes it as lost and schedules a new one; until then no reminder of that team is
  marked.
- A scheduled mutation ignores `idempotencyKey`, so the template passes none. The sweep is safe to run
  twice because it acts only on the time recorded in `res_sweeps` and on appointments still `booked`.

An optional webhook that the business owns and that is called when an appointment becomes `reminded`
is out of scope for this version of the template.

## Functions

Queries for staff (all `access: "member"`, all bounded, `limit` default 100, at most 200 where there is
one):

| Query | For | Reads |
|---|---|---|
| `resDay` | The calendar of one local day, by start time, every status. | `res_appointments` by `by_tenant_start` |
| `resToRemind` | Appointments marked `reminded`, by start time. | `by_tenant_status_start` |
| `resSlots` | Free start times of a service on a local day: `{ day, durationMin, slots }`. `after` (a time from the caller's clock, since a query has no clock) leaves out earlier slots. | settings, service, a window of `by_tenant_start` |
| `resServicesList` | The services by name, active or not. | `by_tenant_name` |
| `resSettingsGet` | The team's settings row, or `null`. | `by_tenant` |
| `resAppointmentGet` | One appointment. | `ctx.db.get` with `{ tenantId }` |

A booking changes only the results of the days and slot lists whose window it falls in; a change in
another team changes none of yours.

Mutations for any member: `resBook` (a service, `startAt`, `customerName`, `customerContact`; `startAt`
must be one of the times `resSlots` lists and not in the past), `resCancel`, `resComplete`. Cancelling
or completing twice returns `{ changed: false }`.

Mutations for an `admin`: `resServiceCreate`, `resServiceUpdate` (name, duration, buffer, `active`;
appointments already booked keep their times, and a service is never deleted, only deactivated), and
`resSettingsSet` (opening hours, UTC offset, slot step of 5 to 240 minutes, reminder lead time; all at
once).

For the business's backend, `access: "server"`: `resCustomerServices` (active services: id, name,
duration), `resCustomerSlots` (same result as `resSlots`) and `resCustomerBook` (same checks as
`resBook`; the appointment is stored with `source: "customer"` and no `createdBy`).

Jobs only (no client can call it): `resReminderSweep`.

## What it does not cover

- Invitations and the admin of members: use the engine's `members` scene (`members.ts`) as the
  template does, or the engine's `scenes/orgs/orgs.ts`, and never write to `members` from here. With
  the orgs scene, an `owner` that has no `admin` token does not pass `{ role: ["admin"] }`.
- Several resources (chairs, rooms, staff members) with their own hours in one team; a team has one
  calendar.
- Daylight saving time and time zone names (see Time zones), opening intervals that cross midnight,
  days off and holidays (change the day's list, or add a table of closed dates and read it where the slots are generated).
- Rescheduling, editing an appointment, recurring appointments, waiting lists, deposits and payments.
- Contacting customers from the engine, including the optional webhook named above, and a customer
  cancelling by themselves.
- Deleting or archiving old appointments: they stay, and a team with years of history still reads
  only the windows it needs, but nothing purges them.
- A screen. This is the backend only.
- Pagination: lists take the first `limit` rows. Add `paginate` over the same indexes when a list
  needs more.

## Copy it into a scenes repo

1. Start from the [scenes-repo template](../scenes-repo), which has `scenes/members.ts`. Do not edit
   `members.ts`.
2. Copy `scenes/booking.ts` of this folder into the `scenes/` folder of your repo, next to `members.ts`.
   `scenes/hello.ts` does not conflict with it; delete it when you no longer need the example.
3. Deploy and check as the scenes repo's `AGENTS.md` says: `deploy` (or `dev`), the access check, and
   the neighbor test. All the public functions here pass `access check --strict`; the neighbor test
   reports the three admin functions as not covered, because a tenant key never passes `{ role }`.
4. Create the first admin of a team with a project key, as in the
   [members doc](https://github.com/vitral-dev/vitral/blob/main/docs/operations/members.md#bootstrap-the-first-admin),
   then call `resSettingsSet` and `resServiceCreate` as that admin before anyone books.

Keep the `res` prefix on anything you add, and start every new index with `tenantId`.

This folder has its own `LICENSE` (MIT), the same as the scenes-repo template, so it can be copied
on its own.

## Tests

`cli/test/template-booking.test.ts` in the Vitral repository loads `templates/scenes-repo/scenes/members.ts`
and `scenes/booking.ts` into a real engine and checks: the engine's `access check --strict`, the
scenes-repo neighbor test, a flow (services, hours, slots, bookings that cannot overlap, cancelling,
completing, the server-key functions), opening hours with a UTC offset, a lunch break and closed
days, concurrent bookings of one slot (exactly one appointment), the reminder sweep through the job
worker (with one pending job for appointments days away, and a lost sweep replaced), that a change in
one team does not wake another team's subscriptions, and the roles of the admin-only and server-only
functions. The workflow `.github/workflows/template-checks.yml` runs it.
