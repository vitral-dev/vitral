// resend:sendEmail: sends one email with `POST https://api.resend.com/emails`. The Resend app
// registers this action when the CLI bundles server.ts. Your app schedules it from one of its
// mutations (`ctx.scheduler.runAt`) and learns the outcome through the `onResult` hook.
import { resendPost } from "../lib/api";
import { resendFail } from "../lib/errors";
import { resendFinish } from "../lib/report";

/** Resend accepts at most 50 recipients in `to`. */
const MAX_TO = 50;
/** Resend's limit for an Idempotency-Key. */
const MAX_IDEMPOTENCY_KEY = 256;
/** Resend's tags: `name` and `value` are ASCII letters, digits, `_` and `-`, up to 256 characters. */
const TAG_PART = /^[A-Za-z0-9_-]{1,256}$/;

const recipients = v.union(v.string(), v.array(v.string()));

/**
 * The action's arguments as the engine hands them over. The engine accepts `null` for any
 * `v.optional(...)` argument, and nothing strips it between `ctx.scheduler.runAt` and the handler.
 */
interface SendEmailInput {
  requestId: string;
  from: string;
  to: string | string[];
  subject: string;
  html?: string | null | undefined;
  text?: string | null | undefined;
  cc?: string | string[] | null | undefined;
  bcc?: string | string[] | null | undefined;
  replyTo?: string | string[] | null | undefined;
  headers?: Record<string, string> | null | undefined;
  tags?: { name: string; value: string }[] | null | undefined;
  idempotencyKey?: string | null | undefined;
}

/** The arguments with every `null` treated as absent, as the rest of this file expects them. */
interface SendEmailArgs {
  requestId: string;
  from: string;
  to: string | string[];
  subject: string;
  html?: string | undefined;
  text?: string | undefined;
  cc?: string | string[] | undefined;
  bcc?: string | string[] | undefined;
  replyTo?: string | string[] | undefined;
  headers?: Record<string, string> | undefined;
  tags?: { name: string; value: string }[] | undefined;
  idempotencyKey?: string | undefined;
}

/** `null` means "not given", like `undefined`: dropped once, here, before anything reads a field. */
function withoutNulls(input: SendEmailInput): SendEmailArgs {
  const args: Record<string, unknown> = {};
  for (const [name, value] of Object.entries(input)) {
    if (value !== null) args[name] = value;
  }
  return args as unknown as SendEmailArgs;
}

function list(value: string | string[]): string[] {
  return typeof value === "string" ? [value] : value;
}

function nonEmpty(value: unknown): value is string {
  return typeof value === "string" && value.trim() !== "";
}

/** The cheap invariants. Returns a message, or `undefined` when the arguments are acceptable. */
function invalid(args: SendEmailArgs): string | undefined {
  if (!nonEmpty(args.requestId)) return "requestId must not be empty";
  if (!nonEmpty(args.from)) return "from must not be empty";
  if (!nonEmpty(args.subject)) return "subject must not be empty";
  if (typeof args.to !== "string" && !Array.isArray(args.to)) return "to is required";
  const to = list(args.to);
  if (to.length < 1 || to.length > MAX_TO) return `to must have 1 to ${MAX_TO} recipients`;
  if (!to.every(nonEmpty)) return "to must not hold an empty address";
  if (!nonEmpty(args.html) && !nonEmpty(args.text)) return "html or text is required";
  const key = args.idempotencyKey;
  if (key !== undefined) {
    if (key.length < 1 || key.length > MAX_IDEMPOTENCY_KEY) {
      return `idempotencyKey must be 1 to ${MAX_IDEMPOTENCY_KEY} characters`;
    }
    // What an HTTP header value can carry (the key is sent as the Idempotency-Key header).
    if (!/^[\x20-\x7e]+$/.test(key) || key !== key.trim()) {
      return "idempotencyKey must be printable ASCII without leading or trailing spaces";
    }
  }
  for (const tag of args.tags ?? []) {
    if (!TAG_PART.test(tag.name) || !TAG_PART.test(tag.value)) {
      return "each tag name and value must be 1 to 256 ASCII letters, digits, underscores or dashes";
    }
  }
  return undefined;
}

/** The JSON body Resend expects: only the fields the caller gave. */
function bodyOf(args: SendEmailArgs): Record<string, unknown> {
  const body: Record<string, unknown> = { from: args.from, to: list(args.to), subject: args.subject };
  if (args.html !== undefined) body.html = args.html;
  if (args.text !== undefined) body.text = args.text;
  // An empty list means "none": it is left out rather than sent as `[]`.
  if (args.cc !== undefined && list(args.cc).length > 0) body.cc = list(args.cc);
  if (args.bcc !== undefined && list(args.bcc).length > 0) body.bcc = list(args.bcc);
  if (args.replyTo !== undefined && list(args.replyTo).length > 0) body.reply_to = list(args.replyTo);
  if (args.headers !== undefined) body.headers = args.headers;
  if (args.tags !== undefined) body.tags = args.tags;
  return body;
}

internalAction("resend:sendEmail", {
  args: {
    requestId: v.string(),
    from: v.string(),
    to: recipients,
    subject: v.string(),
    html: v.optional(v.string()),
    text: v.optional(v.string()),
    cc: v.optional(recipients),
    bcc: v.optional(recipients),
    replyTo: v.optional(recipients),
    headers: v.optional(v.record(v.string())),
    tags: v.optional(v.array(v.object({ name: v.string(), value: v.string() }))),
    idempotencyKey: v.optional(v.string()),
  },
  handler: async (ctx, input) => {
    const args = withoutNulls(input);
    const bad = invalid(args);
    const sent = bad !== undefined ? resendFail(0, "invalid_request", bad) : await resendPost(ctx, "/emails", bodyOf(args), args.idempotencyKey);
    return await resendFinish(ctx, args.requestId, "sendEmail", sent);
  },
});
