// The attempt on which a job's last try runs. `ctx.attempt` counts from 0, and the engine leaves a
// job `failed` at its 4th failure: JOB_FAIL_AT in src/limits.rs is 4 (the original attempt plus
// three retries), so the last attempt is number 3. On that attempt a transient failure is reported
// through the `onResult` hook instead of thrown (lib/report.ts). A unit test reads src/limits.rs and
// fails if JOB_FAIL_AT stops being 4, so an engine change breaks that test and not the users.
export const LAST_ATTEMPT = 3;
