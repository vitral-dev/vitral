# CRM template

A tested example of a multi-tenant B2B app on [Vitral](https://github.com/vitral-dev/vitral): the
backend of a small CRM with companies, contacts, deals on a board, notes, and tasks that are marked
overdue when they fall due. The tenant is the team (`tenantId`). It is meant to be copied and adapted,
not installed.

## What it covers

| Piece | How |
|---|---|
| Tenant | `tenantId` is the team. Every read is an index range or an equality `where` that starts with `tenantId`, every index starts with `tenantId`, and every read, patch and delete of a row by id passes `{ tenantId }`, so another team's row reads as "not found". |
| Access | Reads and writes: `access: "member"` and `await ctx.auth.requireMember(args.tenantId)`. Deleting and reassigning: `access: { role: ["admin"] }` and `requireMember(args.tenantId, { role: ["admin"] })` (a key scoped to a tenant does not pass; see [access](https://github.com/vitral-dev/vitral/blob/main/docs/operations/access.md)). |
| Tables | `crm_companies`, `crm_contacts`, `crm_deals`, `crm_notes`, `crm_tasks` (and `crm_sweeps`, one row per team for the sweep), each with a `defineTable` schema and the indexes at the top of `scenes/crm.ts`. |
| Stages | A fixed list in the file: `lead`, `qualified`, `proposal`, `won`, `lost` (`CRM_STAGES`). Change the list in one place. |
| Clock and ids | Times come from `ctx.now()` and ids from `ctx.newId()` in mutations. There is no `Date` and no `Math.random`. |
| Overdue tasks | One sweep job per team, not one per task. `crmTaskCreate` inserts the task and, in the same transaction, schedules the internal mutation `crmTaskSweep` with `ctx.scheduler.runAt(...)` only if the team's next sweep (the row in `crm_sweeps`) is later than the task's due time, and never more than a day ahead (`CRM_SWEEP_HORIZON_MS`). The sweep marks the open tasks that are due as overdue (an index range on `by_tenant_status_due`, up to 100 per run) and schedules itself for the next open task's due time, or a day from now if that is later. If a sweep job fails for good (the engine gives up after four attempts, for example when the function was missing during a deploy), the next `crmTaskCreate` sees the recorded sweep time is more than 15 minutes in the past, takes it as lost and schedules a new sweep; until then no task of that team is marked. It only touches tasks still `open`, so a task completed before its time stays `done`. |
| Job queue | Every job in the queue, pending or running and even one due in a year, counts against the team's `jobsQueued` limit (10 000 by default, [limits](https://github.com/vitral-dev/vitral/blob/main/docs/operations/limits.md)). When it is full, scheduling fails with `QueueFull` and the whole mutation is rolled back. That is why tasks share a sweep: a job per task would stop a team with 10 000 future tasks from creating tasks and from deleting contacts and deals (`crmPurge` is a job too). A job cannot be cancelled, so a task due before the pending sweep adds one more job, which finds nothing to do when it runs. Because a sweep is never scheduled more than a day ahead, every such leftover job runs within a day: the queue holds at most about one day's worth of sweep triggers per team, not one per task. |
| Idempotency | A scheduled mutation ignores `idempotencyKey` (only a scheduled action keeps it), so the template passes none. `crmTaskSweep` is safe to run twice because it acts only on the time recorded in `crm_sweeps` and on tasks still `open`. |
| Deleting | Deletes go from the leaves up: a company with contacts and a contact with deals are refused. The notes and tasks of a deleted contact or deal are removed in batches by the internal mutation `crmPurge`, which schedules itself again while a batch comes back full. |
| Names | Every function and file-level name starts with `crm` / `CRM_`: all the scenes of a deployment share one namespace. |

## Functions

Queries (all `access: "member"`, all bounded by `limit`, default 100, at most 200):

| Query | For | Reads |
|---|---|---|
| `crmDealsByStage` | One board column. Subscribe once per stage. | `crm_deals` by `by_tenant_stage`, newest move first |
| `crmTasksDue` | The task list: `{ overdue, open }`, each by due time. | `crm_tasks` by `by_tenant_status_due`, two ranges |
| `crmContactTimeline` | A contact's notes (the notes on its deals too) and tasks, newest first. | `crm_notes` and `crm_tasks` by `by_tenant_contact` |
| `crmDealNotes` | The notes on one deal. | `crm_notes` by `by_tenant_deal` |
| `crmContactsList`, `crmCompaniesList` | Lists by name; contacts can be filtered by `companyId`. | `by_tenant_name`, `by_tenant_company` |
| `crmContactGet` | One contact. | `ctx.db.get` with `{ tenantId }` |

A move from `lead` to `qualified` changes only the results of those two columns; a change in another
team changes none of yours. A query has no clock, so "overdue" is the task's `status`, which
`crmTaskSweep` sets after the due time; the client can compare `dueAt` with its own clock for
display.

Mutations for any member: `crmCompanyCreate`, `crmContactCreate`, `crmContactUpdate`,
`crmDealCreate`, `crmDealMove`, `crmNoteAdd`, `crmTaskCreate`, `crmTaskComplete`. `crmTaskCreate` takes a `dueAt` within ten years of now;
`crmContactUpdate` takes `companyId: null` to clear the company.

Mutations for an `admin`: `crmCompanyDelete`, `crmContactDelete`, `crmDealDelete`,
`crmContactReassign`, `crmDealReassign`. A reassign checks that the new owner has a row in `members`
for the team. An owner is a user's `tokenIdentifier` (`"<issuer>|<subject>"`), or `null` for a row
created with a server key.

Jobs only (no client can call them): `crmTaskSweep`, `crmPurge`.

## What it does not cover

- Invitations and the admin of members: use the engine's `members` scene (`members.ts`) as the
  template does, or the engine's `scenes/orgs/orgs.ts`, and never write to `members` from here. Both
  write the same rows this template reads. With the orgs scene, an `owner` that has no `admin` token
  does not pass `{ role: ["admin"] }`.
- Stages per team (a stage table, an order, moving deals out of a deleted stage). A fixed list is
  simpler; a table is the change to make if each team needs its own.
- Editing or deleting a note or a task, changing a task's due time (patch `dueAt` and schedule the sweep the way
  `crmTaskCreate` does), recurring tasks, reminders by email.
- Full-text search, files, custom fields, duplicate detection, import, an audit trail, a
  screen. This is the backend only.
- Pagination: the queries take the newest or first `limit` rows. Add `paginate` over the same
  indexes when a list needs more.

## Copy it into a scenes repo

1. Start from the [scenes-repo template](../scenes-repo), which has `scenes/members.ts`. Do not edit
   `members.ts`.
2. Copy `scenes/crm.ts` of this folder into the `scenes/` folder of your repo, next to `members.ts`.
   `scenes/hello.ts` does not conflict with it; delete it when you no longer need the example.
3. Deploy and check as the scenes repo's `AGENTS.md` says: `deploy` (or `dev`), the access check, and
   the neighbor test. All the public functions here pass `access check --strict`; the neighbor test
   reports the five admin functions as not covered, because a tenant key never passes `{ role }`.
4. Create the first admin of a team with a project key, as in the
   [members doc](https://github.com/vitral-dev/vitral/blob/main/docs/operations/members.md#bootstrap-the-first-admin).

Keep the `crm` prefix on anything you add, and start every new index with `tenantId`.

This folder has its own `LICENSE` (MIT), the same as the scenes-repo template, so it can be copied
on its own.

## Tests

`cli/test/template-crm.test.ts` in the Vitral repository loads `templates/scenes-repo/scenes/members.ts`
and `scenes/crm.ts` into a real engine and checks: the engine's `access check --strict`, the
scenes-repo neighbor test, a flow (company, contact, deal, stage move, notes, a task that becomes
overdue through the job worker), that a change in one team does not wake another team's deals
subscription, and that a member who is not an admin cannot delete or reassign. The
workflow `.github/workflows/template-checks.yml` runs it.
