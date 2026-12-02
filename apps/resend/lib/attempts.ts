// The attempt policy the Resend app shares with the other apps.

/**
 * `ctx.attempt` (0-based) of the last attempt of a job. It is tied to `JOB_FAIL_AT` in
 * src/limits.rs, the number of attempts after which the engine marks a job `failed`: this is
 * `JOB_FAIL_AT - 1` (4 attempts, numbered 0 to 3). test/resend.test.ts reads src/limits.rs and
 * fails if `JOB_FAIL_AT` changes, so an engine change breaks that test and not a user's emails.
 *
 * Before this attempt a transient failure (no answer, 429, 5xx) throws, so the job retries. On this
 * attempt, with the `onResult` hook bound, it is reported as `ok: false` with
 * `error.code = "retries_exhausted"` instead, so the project learns the outcome. With no hook bound
 * it throws, and the job ends `failed`.
 */
export const LAST_ATTEMPT = 3;
