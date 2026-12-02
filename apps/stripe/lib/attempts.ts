// The last attempt of a job. `ctx.attempt` counts the failed attempts before this run (0 on the
// first), and the engine fails a job for good when its failed attempts reach `JOB_FAIL_AT`
// (src/limits.rs, 4: `jobs::fail_job` marks it `failed` once `attempts + 1 >= JOB_FAIL_AT`). So the
// 4th and last run has `ctx.attempt === 3`: `JOB_FAIL_AT - 1`. test/stripe.test.ts reads
// src/limits.rs and fails if `JOB_FAIL_AT` changes, so this number cannot drift silently.
//
// On that run a transient failure is reported to the hook as `retries_exhausted` instead of thrown:
// a throw would end the job `failed` with nobody told.
export const LAST_ATTEMPT = 3;
